use super::*;
use crate::program::executable;
use std::process::Command;

// Simulate GCC subprogram selection even when testing on a Mac. The compiler
// would succeed if the launcher silently retried its first failure.
#[test]
fn gcc_tools_are_keyed_and_compiler_failure_is_final() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let launcher = publish(&root).unwrap();
    // The kernel can refuse to execute a just-written file while
    // another test's child still holds its inherited writer (ETXTBSY).
    // Read the launcher as input and execute only installed fixtures.
    let fixtures = Path::new("tests/support").canonicalize().unwrap();
    let compiler = fixtures.join("g++-15");
    let ccache = fixtures.join("cache");
    for subprogram in ["cc1plus", "as"] {
        std::os::unix::fs::symlink("/bin/sh", root.join(subprogram)).unwrap();
    }
    for (host, key, value) in [
        ("linux", "PROBE", "ordinary"),
        ("linux", "PROBE", "pch"),
        ("linux", "PROBE", "quoted"),
        ("linux", "PROBE", "raw"),
        ("linux", "PROBE", "prefix"),
        ("linux", "PROBE", "prefix_then_pch"),
        ("linux", "PROBE", "unquoted"),
        ("linux", "PROBE", "failed"),
        ("linux", "PROBE", "structured"),
        ("linux", "GCC_EXEC_PREFIX", "other"),
        ("linux", "COMPILER_PATH", "other"),
        ("macos", "PROBE", "ordinary"),
        ("macos", "GCC_EXEC_PREFIX", "other"),
    ] {
        let mut run = Command::new("/bin/bash");
        run.arg(&launcher);
        run.current_dir(&root)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HGL_AI_CXX_HOST", host)
            .env("CCACHE_STATSLOG", root.join(LOG))
            .env("HGL_AI_CCACHE", &ccache)
            .env("DEPENDENCIES_OUTPUT", "env.d")
            .env("SUNPRO_DEPENDENCIES", "sun.d")
            .env(key, value)
            .arg(&compiler)
            .args((value == "structured").then_some("-fdeps-file=structured.json"))
            .args([
                "-MD",
                "-MF",
                "module.d",
                "-c",
                "module.cpp",
                "-o",
                "module.o",
            ]);
        assert_eq!(run.status().unwrap().code(), Some(42));
        assert!(!root.join("leaked-env").exists());
        assert!(!root.join("unexpected-probe").exists());
        assert_eq!(fs::read_to_string(root.join("calls")).unwrap(), "compile\n");
        fs::remove_file(root.join("calls")).unwrap();
        let key = root.join("key");
        if host == "linux" && value == "ordinary" {
            assert!(!root.join(LOG).exists());
            assert_eq!(
                fs::read_to_string(&key).unwrap(),
                format!("{0}/cc1plus:{0}/as", root.display())
            );
            fs::remove_file(key).unwrap();
        } else {
            assert!(!key.exists());
            let marker = if matches!(value, "pch" | "quoted" | "prefix_then_pch") {
                "imp"
            } else {
                "oth"
            };
            assert_eq!(
                fs::read_to_string(root.join(LOG)).unwrap(),
                format!("#\0:{marker}\n")
            );
            fs::remove_file(root.join(LOG)).unwrap();
        }
    }
}

#[test]
fn explicit_pch_requests_are_distinct_from_other_flag_bypasses() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let launcher = publish(&root).unwrap();
    let log = root.join(LOG);
    for host in ["linux", "macos"] {
        for (flags, reason) in [
            (&["-include", "ordinary.h"][..], "oth"),
            (&["-includeordinary.h"], "oth"),
            (&["-imacros", "ordinary.h", "-Winvalid-pch"], "oth"),
            (&["-o", "-include-pch"], "oth"),
            (&["-MF", "-include-pch"], "oth"),
            (&["-I", "-include-pch"], "oth"),
            (&["-iframework", "-include-pch"], "oth"),
            (&["-iprefix", "-include-pch"], "oth"),
            (&["-iwithprefix", "-include-pch"], "oth"),
            (&["-iwithprefixbefore", "-include-pch"], "oth"),
            (&["-index-store-path", "-include-pch"], "oth"),
            (&["-include-pch=ordinary.h"], "oth"),
            (&["-include", "-pch=ordinary.h"], "oth"),
            (&["-o", "-Wp,-include-pch,force.pch"], "oth"),
            (&["-Wp,-include,ordinary.h"], "oth"),
            (&["-Wp,-dependency-file,-include-pch,-MT,ordinary.o"], "oth"),
            (
                &[
                    "-Xclang",
                    "-fdebug-compilation-dir",
                    "-Xclang",
                    "-include-pch",
                ],
                "oth",
            ),
            (&["-Wp,-dependency-file,,-include-pch,force.pch"], "oth"),
            (&["-Wp,-MD,-include-pch"], "oth"),
            (&["-Wp,,-MD,-include-pch"], "oth"),
            (&["-Wp,,,-MMD,-include-pch"], "oth"),
            (&["-Wp,,-include-pch,force.pch"], "exp"),
            (&["@flags.rsp"], "unk"),
            (&["-Xclang", "-unknown", "-Xclang", "-include-pch"], "unk"),
            (
                &[
                    "-Xclang",
                    "-dependency-file",
                    "-Wp,-include-pch,force.pch",
                    "-Xclang",
                    "deps.d",
                ],
                "exp",
            ),
            (
                &[
                    "-Xclang",
                    "-dependency-file",
                    "-Wp,-D,DUMMY",
                    "-Xclang",
                    "-include-pch",
                ],
                "oth",
            ),
            (
                &["-Xclang", "-dependency-file", "-Xclang", "-include-pch"],
                "oth",
            ),
            (
                &["-Xpreprocessor", "-MF", "-Xpreprocessor", "-include-pch"],
                "oth",
            ),
            (
                &["-Wp,-dependency-file,-include-pch,-include-pch,force.pch"],
                "exp",
            ),
            (&["-Wp,-include-pch,force.pch"], "exp"),
            (&["-Wp,-D,FLAG,-include-pch,force.pch"], "exp"),
            (&["-include-pch", "private.pch"], "exp"),
            (
                &["-Xclang", "-include-pch", "-Xclang", "private.pch"],
                "exp",
            ),
            (&["-include", "private.gch"], "exp"),
            (
                &["-Btools", "-Winvalid-pch", "-include", "private.h"],
                "exp",
            ),
            (&["-include", "private.h", "-Winvalid-pch"], "exp"),
        ] {
            // echo proves the compiler receives its original argument list.
            let out = Command::new("/bin/bash")
                .arg(&launcher)
                .env_clear()
                .env("TMPDIR", &root)
                .env("HGL_AI_CXX_HOST", host)
                .env("HGL_AI_CCACHE", "/usr/bin/false")
                .env("CCACHE_STATSLOG", &log)
                .arg("/bin/echo")
                .args(["-c", "unit.cpp"])
                .args(flags)
                .output()
                .unwrap();
            assert!(out.status.success());
            assert_eq!(
                String::from_utf8(out.stdout).unwrap(),
                format!("-c unit.cpp {}\n", flags.join(" "))
            );
            let record = fs::read_to_string(&log).unwrap();
            assert!(record.len() <= "# bypass\n".len());
            assert_eq!(record, format!("#\0:{reason}\n"), "{flags:?}");
            fs::remove_file(&log).unwrap();
        }
    }
}

/// hgl-ai#4609: a step finds the real compiler first. It is the one that the step hashed.
#[test]
fn the_hashed_clang_of_apple_is_cached_by_its_own_path_and_no_other_is() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let launcher = publish(&root).unwrap();
    for dir in ["apple", "other"] {
        let clang = root.join(dir).join("clang++");
        fs::create_dir(root.join(dir)).unwrap();
        executable(&clang, "#!/bin/sh\necho compiled\n");
    }
    for (dir, apple, cached) in [
        ("apple", Some("apple"), true),
        ("other", Some("apple"), false),
        ("apple", None, false),
    ] {
        let mut run = Command::new("/bin/bash");
        run.arg(&launcher)
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", root.join(dir).display()),
            )
            .env("HGL_AI_CXX_HOST", "macos")
            .env("HGL_AI_CCACHE", "/bin/echo")
            .envs(apple.map(|a| ("HGL_AI_CXX_APPLE", root.join(a))))
            .args(["clang++", "-c", "unit.cpp", "-o", "unit.o"]);
        let out = run.output().unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        assert_eq!(
            text.starts_with("clang++ "),
            cached,
            "{dir} {apple:?}: {text}"
        );
        assert_eq!(text == "compiled\n", !cached, "{dir} {apple:?}: {text}");
    }
}

/// hgl-ai#2173, hgl-ai#2178: no header list of an earlier compile decides a hit.
#[test]
fn every_cached_compile_is_keyed_on_its_preprocessed_source() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let clang = root.join("clang++");
    executable(
        &clang,
        "#!/bin/sh\necho \"$CCACHE_NODIRECT $CCACHE_NOHASHDIR \
         ${CCACHE_DEPEND-no} ${CCACHE_DIRECT-no} ${CCACHE_HASHDIR-no}\"\n",
    );
    for flag in ["-MD", "-MMD"] {
        // env stands in for ccache and runs the compiler with what it was given.
        let out = Command::new("/bin/bash")
            .arg(publish(&root).unwrap())
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
            .env("HGL_AI_CXX_HOST", "macos")
            .env("HGL_AI_CXX_APPLE", &root)
            .env("HGL_AI_CCACHE", "/usr/bin/env")
            .envs(["CCACHE_DEPEND", "CCACHE_DIRECT", "CCACHE_HASHDIR"].map(|key| (key, "1")))
            .args(["clang++", flag, "-c", "unit.cpp"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{flag}");
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            "1 1 no no no\n",
            "{flag}"
        );
    }
}

/// hgl-ai#7522: a program that needs its absolute `__FILE__` says so in its own calls.
#[test]
fn a_call_can_keep_its_absolute_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    executable(
        &root.join("clang++"),
        "#!/bin/sh\necho \"${CCACHE_BASEDIR-none}\"\n",
    );
    for (flag, base) in [
        ("-DOTHER", "job"),
        ("-DHGL_AI_ABSOLUTE_PATHS_NOT", "job"),
        ("-DHGL_AI_ABSOLUTE_PATHS", "none"),
        ("-DHGL_AI_ABSOLUTE_PATHS=1", "none"),
    ] {
        // env stands in for ccache and runs the compiler with what it was given.
        let out = Command::new("/bin/bash")
            .arg(publish(&root).unwrap())
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
            .env("HGL_AI_CXX_HOST", "macos")
            .env("HGL_AI_CXX_APPLE", &root)
            .env("HGL_AI_CCACHE", "/usr/bin/env")
            .env("CCACHE_BASEDIR", "job")
            .args(["clang++", flag, "-c", "unit.cpp"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{flag}");
        let text = String::from_utf8(out.stdout).unwrap();
        assert_eq!(text.trim_end(), base, "{flag}");
    }
}

// Each source stays as it is. Only the header that the compiler reads for it changes.
fn changed_headers(work: &Path, env: &[(String, String)]) {
    let work = work.join("headers");
    fs::create_dir(&work).unwrap();
    let out = replay_shell()
        .current_dir(&work)
        .envs(env.iter().cloned())
        .env("CCACHE_STATSLOG", work.join(LOG))
        .arg("-ec")
        .arg(
            r##"
            check() {
                "$CXX" "$@" -MF unit.d -o unit.o
                "$HGL_AI_REAL_CXX" "$@" -MF plain.d -o plain.o
                "$CXX" unit.o -o actual
                "$HGL_AI_REAL_CXX" plain.o -o expected
                ./actual > actual.txt
                ./expected > expected.txt
                cmp actual.txt expected.txt
                grep -qx "$want" actual.txt
            }
            mkdir system fallback generated
            printf '#include <%s>\n#include <stdio.h>\nint main() { printf("%%d\\n", VALUE); }\n' \
                sys_value.h > system.cpp
            printf '#include "%s"\n#include <stdio.h>\nint main() { printf("%%d\\n", VALUE); }\n' \
                config.h > hidden.cpp
            for want in 1 2; do
                echo "#define VALUE $want" > system/sys_value.h
                check -isystem system -MMD -c system.cpp
            done
            want=3
            echo '#define VALUE 3' > fallback/config.h
            check -Igenerated -Ifallback -MD -c hidden.cpp
            want=4
            echo '#define VALUE 4' > generated/config.h
            check -Igenerated -Ifallback -MD -c hidden.cpp
            check -Igenerated -Ifallback -MD -c hidden.cpp
        "##,
        )
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Four different inputs, and the last one again.
    let counts = parse(&fs::read(work.join(LOG)).unwrap());
    assert_eq!((counts.hits, counts.misses, counts.uncacheable), (1, 4, 0));
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires Apple Clang"]
fn apple_paths_depfiles_and_forced_includes() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let out = replay_shell()
        .current_dir(&root)
        .env("CXX", publish(&root).unwrap())
        .env("HGL_AI_REAL_CXX", "/usr/bin/clang++")
        .env("HGL_AI_CXX_HOST", "macos")
        .env("HGL_AI_CCACHE", "/usr/bin/false")
        .env("CCACHE_STATSLOG", root.join(LOG))
        .arg("-ec")
        .arg(
            r#"
            mkdir -p ./-include-pch/Example.framework/Headers
            echo '#define EXAMPLE 17' > ./-include-pch/Example.framework/Headers/X.h
            echo '#include <Example/X.h>' > framework.cpp
            echo 'static_assert(EXAMPLE == 17, "missing framework");' >> framework.cpp
            if "$HGL_AI_REAL_CXX" -c framework.cpp 2>/dev/null; then exit 1; fi
            "$CXX" -c framework.cpp -iframework -include-pch
            echo 'int ordinary;' > ordinary.cpp
            for opt in -iprefix -iwithprefix -iwithprefixbefore -index-store-path; do
                "$CXX" -c ordinary.cpp "$opt" -include-pch
            done
            mkdir deps
            cd deps
            for opt in -MD -MMD; do
                for empty in '' ',' ',,'; do
                    "$CXX" -c ../ordinary.cpp "-Wp,$empty$opt,-include-pch"
                    grep -q '^ordinary.o:' ./-include-pch
                    mv ./-include-pch "deps$opt$empty.d"
                done
            done
            echo '#define VALUE 17' > ./-pch=ordinary.h
            echo 'static_assert(VALUE == 17, "missing header");' > unit.cpp
            "$CXX" -c unit.cpp -include-pch=ordinary.h -o joined.o
            "$CXX" -c unit.cpp -include -pch=ordinary.h -o separate.o
            cmp joined.o separate.o
            "$CXX" -x c++-header ./-pch=ordinary.h -o force.pch
            "$CXX" -c unit.cpp -include-pch force.pch
        "#,
        )
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let log = fs::read_to_string(root.join(LOG)).unwrap();
    assert_eq!(log, format!("{}#\0:exp\n", "#\0:oth\n".repeat(13)));
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "requires Apple Clang"]
fn apple_forwarding_and_response_files() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let launcher = publish(&root).unwrap();
    let output = replay_shell()
        .current_dir(&root)
        .env("CXX", launcher)
        .env("HGL_AI_REAL_CXX", "/usr/bin/clang++")
        .env("HGL_AI_CXX_HOST", "macos")
        .env("HGL_AI_CCACHE", "/usr/bin/false")
        .env("CCACHE_STATSLOG", root.join(LOG))
        .arg("-ec")
        .arg(r#"
            echo '#define PCH_VALUE 17' > force.h
            echo 'static_assert(PCH_VALUE == 17, "missing PCH");' > unit.cpp
            echo 'int f() { return 3; }' > ordinary.cpp
            "$CXX" -x c++-header force.h -o force.pch
            if "$HGL_AI_REAL_CXX" -c unit.cpp 2>/dev/null; then exit 1; fi
            for flag in -fno-pch-timestamp -fno-validate-pch -fpch-instantiate-templates; do
                CCACHE_STATSLOG=pch.stats "$CXX" -c unit.cpp -Xclang "$flag" -Xclang -include-pch -Xclang force.pch
            done
            "$CXX" -c unit.cpp -o output.o -Xclang -dependency-file -Wp,-include-pch,force.pch -Xclang deps.d -Xclang -MT -Xclang output.o
            grep -q '^output.o:' deps.d
            "$CXX" -c ordinary.cpp -Xclang -dependency-file -Wp,-D,DUMMY -Xclang -include-pch -Xclang -MT -Xclang ordinary.o
            grep -q '^ordinary.o:' ./-include-pch
            "$CXX" -c ordinary.cpp -Xclang -fdebug-compilation-dir -Xclang -include-pch
            echo '-include-pch force.pch' > flags.rsp
            "$CXX" -c unit.cpp @flags.rsp
        "#)
        .output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let pch = parse(&fs::read(root.join("pch.stats")).unwrap());
    assert_eq!(pch.uncacheable, 3);
    assert_eq!(pch.breakdown.map(|counts| counts.explicit_pch), Some(3));
    let log = fs::read(root.join(LOG)).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&log),
        "#\0:exp\n#\0:oth\n#\0:oth\n#\0:unk\n"
    );
    let stats = parse(&log);
    assert_eq!(stats.uncacheable, 4);
    assert_eq!(stats.breakdown, None);
}

fn replay_shell() -> Command {
    let mut cmd = Command::new("/bin/sh");
    clear_inherited(&mut cmd);
    cmd
}

// Keep the consumer and its ordinary header byte-identical throughout. Only
// the implicit .gch changes. A missed PCH would encounter the #error.
#[cfg(target_os = "linux")]
fn rebuilt_implicit_pch(work: &Path, env: &[(String, String)]) {
    fs::write(work.join("implicit.h"), "#error missing implicit PCH\n").unwrap();
    fs::write(
        work.join("implicit.cpp"),
        r#"#include "implicit.h"
extern "C" int puts(const char*);
int main() { puts(captured); }
"#,
    )
    .unwrap();
    let out = replay_shell()
        .current_dir(work)
        .envs(env.iter().cloned())
        .env("CCACHE_STATSLOG", work.join(LOG))
        .arg("-ec")
        .arg(
            r#"
            for value in first second; do
                printf 'constexpr char captured[] = "%s";\n' "$value" > input.h
                "$CXX" -x c++-header input.h -o implicit.h.gch
                "$CXX" -MD -MF implicit.d -c implicit.cpp -o implicit.o
                "$CXX" implicit.o -o actual-pch
                "$HGL_AI_REAL_CXX" implicit.cpp -o expected-pch
                test "$(./expected-pch)" = "$value"
                test "$(./actual-pch)" = "$value"
            done
        "#,
        )
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(work.join(LOG)).unwrap(),
        "#\0:imp\n#\0:imp\n"
    );
}

#[test]
#[ignore = "requires the recipe's platform archive in HGL_AI_TEST_CCACHE_ARCHIVE and C++ compiler"]
fn cross_job_objects_follow_compiler_inputs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    // The lane's root on another disk than the checkouts, as on a live host (hgl-ai#6257).
    let lane = super::store::tests::other_disk();
    let local = Local::new(lane.path().into(), Default::default(), Default::default());
    let local = local.cxx_cache_gib(1);
    let recipe = crate::Recipe::parse(include_str!("../tests/fixtures/ccache.toml")).unwrap();
    let (step, suffix) = if cfg!(target_os = "macos") {
        ("macos-sdk-plain", "pch")
    } else {
        ("sdk-sanitize", "gch")
    };
    let step = recipe.steps.iter().find(|s| s.name == step).unwrap();
    // A PATH alias would bypass the launcher's Apple driver allowlist.
    let cxx = if cfg!(target_os = "macos") {
        "/usr/bin/clang++"
    } else {
        &step.env["CXX"]
    };
    let mut config = step.cxx_cache.clone().unwrap();
    let source = recipe
        .sources
        .iter()
        .find(|s| s.name == config.source)
        .unwrap();
    let archive = std::env::var_os("HGL_AI_TEST_CCACHE_ARCHIVE").unwrap();
    let archives = crate::exec::source::archive_dir(&local.sources_dir()).unwrap();
    fs::copy(archive, archives.join(&source.sha256)).unwrap();
    three_builds(&local, &root, source, &config, cxx);
    renamed_jobs(&local, &root, source, &config, cxx);
    for (i, (mode, header, flag, hits)) in [
        ("plain", 1, 1, 0),
        ("plain", 1, 1, 0), // the prior checkout cannot populate this cache
        ("plain", 1, 1, 1), // only this build's own cache can hit
        ("sanitize", 1, 1, 0),
        ("plain", 2, 1, 0),
        ("plain", 1, 2, 0),
        ("plain", 1, 1, 1),
    ]
    .into_iter()
    .enumerate()
    {
        let job = root.join(format!("job {}", i.min(1)));
        let work = job.join("programs");
        fs::create_dir_all(work.join("system")).unwrap();
        let path = job.display().to_string();
        let ws = Workspace {
            src: path.clone(),
            build: path.clone(),
            tmp: path.clone(),
            job: Some(path.clone()),
            clone: None,
            base_sha: None,
            slot: false,
        };
        let tools = local
            .ccache_tools(&ws, source, &job, &Cancel::default())
            .unwrap();
        config.mode = mode.into();
        let mut env = vec![("CXX".into(), cxx.into())];
        configure(
            &config,
            Some(&tools),
            None,
            &ws,
            &recipe.repo,
            &path,
            &mut env,
        );
        if i > 1 {
            fs::remove_file(job.join(LOG)).unwrap();
        }
        if i == 0 {
            changed_headers(&work, &env);
            #[cfg(target_os = "macos")]
            {
                extensionless_bypass(&ws, &work.join("extensionless"), &env);
                mixed_bypass_logs(&ws, &work, &env);
            }
            // With any prefix the filename can mimic two complete records.
            // The launcher still runs ccache and flags the ambiguity once.
            let dir = "fixture\ninternal_error\n# suffix";
            fs::create_dir(work.join(dir)).unwrap();
            fs::write(work.join(dir).join("input.cpp"), "int extra;\n").unwrap();
            let out = replay_shell()
                .current_dir(&work)
                .envs(env.iter().cloned())
                .env("CCACHE_STATSLOG", work.join(LOG))
                .env("INPUT", format!("{dir}/input.cpp"))
                .args(["-ec", r#""$CXX" -c "$INPUT" -o extra.o"#])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let stats = stats(&ws, work.to_str().unwrap()).unwrap();
            assert_eq!((stats.hits, stats.misses, stats.uncacheable), (0, 1, 1));
            assert_eq!(stats.breakdown, None);
        }
        #[cfg(target_os = "linux")]
        if i == 1 {
            rebuilt_implicit_pch(&work, &env);
        }
        let pch = job.join("fixed.h");
        fs::write(&pch, "inline constexpr char captured[] = __FILE__;\n").unwrap();
        fs::write(
            work.join("system/timestamp.h"),
            "inline constexpr char stamp[] = __TIME__;\n",
        )
        .unwrap();
        fs::write(work.join("value.h"), format!("#define VALUE {header}\n")).unwrap();
        fs::write(
            work.join("module.cpp"),
            r#"
#include <timestamp.h>
#include <stdio.h>
int f();
int main() { printf("%s %s %d\n", captured, stamp, f()); }
"#,
        )
        .unwrap();
        fs::write(
            work.join("entry.cpp"),
            "#include \"value.h\"\nint f() { return VALUE + FLAG; }",
        )
        .unwrap();
        let out = replay_shell()
            .current_dir(&work)
            .envs(env)
            .env("tool", "ninja")
            .env("digest", "kept")
            .env("PCH", &pch)
            .env("SUFFIX", suffix)
            .env("FLAG", flag.to_string())
            .env("SOURCE_DATE_EPOCH", (946684800 + i).to_string())
            .arg("-ec")
            .arg(format!("{}{}{}", CHECK_TOOL, if cfg!(target_os = "macos") { APPLE_COMPILER } else { "" }, r#"
                test "$tool" = ninja
                test "$digest" = kept
                set -- -std=c++23 -g "-DFLAG=$FLAG"
                "$CXX" "$@" -isystem system -x c++-header "$PCH" -o "$PCH.$SUFFIX"
                "$CXX" "$@" -isystem system -Winvalid-pch -include "$PCH" -MD -MF module.d -c module.cpp -o module.o
                "$CXX" "$@" -MD -MF entry.d -c entry.cpp -o entry.o
                "$CXX" module.o entry.o -o demo
                "$HGL_AI_REAL_CXX" "$@" -isystem system -Winvalid-pch -include "$PCH" -c module.cpp -o reference.o
                "$HGL_AI_REAL_CXX" "$@" -c entry.cpp -o value.o
                "$HGL_AI_REAL_CXX" reference.o value.o -o reference
                ./demo > actual
                ./reference > expected
                cmp actual expected
            "#))
            .output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            fs::read_to_string(work.join("actual"))
                .unwrap()
                .contains(pch.to_str().unwrap())
        );
        let counts = stats(&ws, &path).unwrap();
        assert_eq!(
            counts.breakdown,
            Some(CxxUncacheable {
                explicit_pch: 1,
                ..Default::default()
            })
        );
        assert_eq!(
            (counts.hits, counts.misses, counts.uncacheable),
            (hits, 1 - hits, 1),
            "job {i}: {}",
            fs::read_to_string(job.join(LOG)).unwrap()
        );
    }
    // Last: a host can refuse the mounts, and the cases before do not need them.
    #[cfg(target_os = "linux")]
    mounted_replay(&local, &root, source, &config, cxx);
}

#[cfg(target_os = "macos")]
fn mixed_bypass_logs(ws: &Workspace, root: &Path, env: &[(String, String)]) {
    for output in [false, true] {
        let work = root.join(if output { "output" } else { "source" });
        let input = "bypass\ninternal_error\n# suffix/input.cpp";
        fs::create_dir_all(work.join(input).parent().unwrap()).unwrap();
        fs::write(work.join(input), format!("int raw_{};", u8::from(output))).unwrap();
        let out = replay_shell()
            .current_dir(&work)
            .envs(env.iter().cloned())
            .env("CCACHE_STATSLOG", work.join(LOG))
            .env("INPUT", input)
            .env("OUTPUT", output.to_string())
            .arg("-ec")
            .arg(
                r#"
                if [ "$OUTPUT" = true ]; then
                    echo 'int unrelated;' > unrelated.cpp
                    "$CXX" -c unrelated.cpp -o bypass
                    test -s bypass
                else
                    echo 'int traced;' > bypass
                    "$CXX" -x c++ -c bypass -ftime-trace -o trace.o
                    test -s trace.o
                fi
                "$HGL_AI_CCACHE" "$HGL_AI_REAL_CXX" -c "$INPUT" -o raw.o
                test -s raw.o
            "#,
            )
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let counts = stats(ws, work.to_str().unwrap()).unwrap();
        let totals = if output { (0, 2, 1) } else { (0, 1, 2) };
        assert_eq!((counts.hits, counts.misses, counts.uncacheable), totals);
        assert_eq!(counts.breakdown, None, "output={output}");
    }
}

#[cfg(target_os = "macos")]
fn extensionless_bypass(ws: &Workspace, work: &Path, env: &[(String, String)]) {
    fs::create_dir(work).unwrap();
    let out = replay_shell()
        .current_dir(work)
        .envs(env.iter().cloned())
        .env("CCACHE_STATSLOG", work.join(LOG))
        .arg("-ec")
        .arg(
            r#"
            echo 'int traced;' > bypass
            echo 'int ordinary;' > ordinary.cpp
            "$CXX" -x c++ -c bypass -ftime-trace -o trace.o
            "$CXX" -x c++ -c bypass -fmodules -o modules.o
            "$CXX" -x c++ -c bypass -o - > stdout.o
            "$CXX" -c ordinary.cpp -o ordinary.o
            test -s trace.o && test -s modules.o && test -s stdout.o && test -s ordinary.o
        "#,
        )
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let literal = fs::read(work.join(LITERAL_LOG)).unwrap();
    assert_eq!(
        literal,
        b"# bypass\nunsupported_compiler_option\n# bypass\ncould_not_use_modules\n\
          # bypass\noutput_to_stdout\n"
    );
    let raw = fs::read(work.join(LOG)).unwrap();
    assert!(raw.starts_with(b"# ordinary.cpp\ncache_miss\n"));
    let counts = stats(ws, work.to_str().unwrap()).unwrap();
    assert_eq!((counts.hits, counts.misses, counts.uncacheable), (0, 1, 3));
    assert_eq!(counts.breakdown.unwrap().ccache, 3);
}

#[test]
fn stats_logs_share_the_cutoff_and_reject_links() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let path = root.to_str().unwrap();
    let ws = Workspace {
        src: path.into(),
        build: path.into(),
        tmp: path.into(),
        job: Some(path.into()),
        clone: None,
        base_sha: None,
        slot: false,
    };
    assert_eq!(stats(&ws, path), None);
    let literal = root.join(LITERAL_LOG);
    let record = b"# bypass\nunsupported_compiler_option\n";
    fs::write(&literal, record).unwrap();
    assert_eq!(stats(&ws, path).unwrap().breakdown.unwrap().ccache, 1);
    let raw = root.join(LOG);
    let mut log = b"# input.cpp\ncache_miss\n".to_vec();
    log.resize((16 << 20) - record.len() - 1, b'x');
    log.push(b'\n');
    fs::write(&raw, log).unwrap();
    let counts = stats(&ws, path).unwrap();
    assert_eq!((counts.misses, counts.uncacheable), (1, 1));
    #[cfg(target_os = "macos")]
    {
        // The cache stand-in writes nothing. Only the launcher sees this
        // ambiguous output name, with both logs already at the shared cap.
        let status = Command::new("/bin/bash")
            .arg(publish(&root).unwrap())
            .current_dir(&root)
            .env_clear()
            .env("HGL_AI_CXX_HOST", "macos")
            .env("HGL_AI_CCACHE", "/usr/bin/true")
            .env("CCACHE_STATSLOG", &raw)
            .args([
                "/usr/bin/clang++",
                "-c",
                "ordinary.cpp",
                "-o",
                "result\n# out.o",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        let flagged = stats(&ws, path).expect("ambiguity must not exceed the cutoff");
        assert_eq!(
            (flagged.hits, flagged.misses, flagged.uncacheable),
            (0, 1, 1)
        );
        assert_eq!(flagged.breakdown, None);
    }
    fs::OpenOptions::new()
        .append(true)
        .open(&literal)
        .unwrap()
        .write_all(b"\n")
        .unwrap();
    assert_eq!(stats(&ws, path), None);
    fs::remove_file(&literal).unwrap();
    fs::write(&raw, b"# ordinary.cpp\ncache_miss\n").unwrap();
    let warning = root.join("ccache.stats.ambiguous");
    #[cfg(target_os = "macos")]
    fs::remove_dir(&warning).unwrap();
    std::os::unix::fs::symlink("missing", &warning).unwrap();
    let flagged = stats(&ws, path).unwrap();
    assert_eq!(flagged.misses, 1);
    assert_eq!(flagged.breakdown, None);
    std::os::unix::fs::symlink(&raw, &literal).unwrap();
    assert_eq!(stats(&ws, path), None);
}

/// Run `script` in `dir` as a step with a cache: after the check of the tool and, on macOS,
/// of the compiler.
fn launch(dir: &Path, env: Vec<(String, String)>, script: &str) {
    let apple = if cfg!(target_os = "macos") {
        APPLE_COMPILER
    } else {
        ""
    };
    let out = replay_shell()
        .current_dir(dir)
        .envs(env)
        .arg("-ec")
        .arg(format!("{CHECK_TOOL}{apple}{script}"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

// Two successive first-parent commits have the same tree. Give the third
// build only the second cache, which contains no locally compiled results.
fn three_builds(local: &Local, root: &Path, source: &Source, config: &CxxCache, cxx: &str) {
    let work = root.join("seed #1 %");
    let tree = "c".repeat(40);
    let mut history = String::new();
    let mut previous = None;
    for i in 1..=3 {
        let ws = super::store::tests::tree_workspace(&work, &format!("replay {i}"));
        let job = PathBuf::from(&ws.build);
        let path = ws.build.clone();
        let tools = local
            .ccache_tools(&ws, source, &job, &Cancel::default())
            .unwrap();
        let mut store = local.store_for(&ws, "demo");
        store.seed = store.select(&history).unwrap();
        if i > 1 {
            let seed = store.seed.as_ref().unwrap();
            assert_eq!(seed.commit, (i - 1).to_string().repeat(40));
            assert_ne!(previous.as_ref(), Some(&seed.path));
            previous = Some(seed.path.clone());
        }
        let mut env = vec![("CXX".into(), cxx.into())];
        configure(
            config,
            Some(&tools),
            store.seed.as_ref(),
            &ws,
            "demo",
            &path,
            &mut env,
        );
        launch(
            &job,
            env,
            r#"
                for n in 1 2 3; do
                    echo "int f$n(){ return $n; }" > "$n.cpp"
                    "$CXX" -g -MD -MF "$n.d" -c "$n.cpp" -o "$n.o"
                    test -s "$n.o"
                    test -s "$n.d"
                done
            "#,
        );
        let counts = stats(&ws, &path).unwrap();
        assert_eq!(counts.breakdown, Some(CxxUncacheable::default()));
        let log = fs::read_to_string(job.join(LOG)).unwrap();
        let hits = if i == 1 { 0 } else { 3 };
        assert_eq!(
            (counts.hits, counts.misses, counts.uncacheable),
            (hits, 3 - hits, 0),
            "build {i}: {log}"
        );
        assert_eq!(log.matches("remote_storage_hit").count(), hits as usize);
        if i == 3 {
            // Even on a passing build, automatic cleanup would make
            // this cache incomplete. Force the same counter to advance.
            let cleanup = replay_shell()
                .env("CCACHE_CONFIGPATH", "/dev/null")
                .env("CCACHE_DIR", job.join("ccache"))
                .env("CCACHE_MAXSIZE", "1Ki")
                .arg("-ec")
                .arg(r#"exec "$1" --cleanup"#)
                .arg("cleanup")
                .arg(&tools.ccache)
                .output()
                .unwrap();
            assert!(cleanup.status.success());
            let error = store.publish(&ws, &tree, false).unwrap_err();
            assert!(error.to_string().contains("after cleanup"), "{error}");
        } else {
            store.publish(&ws, &tree, false).unwrap();
        }
        assert!(!job.join("ccache").exists());
        history = format!("{} {tree}\n{history}", i.to_string().repeat(40));
    }
    super::super::remove_dir(&work.join(".builder")).unwrap();
}

/// hgl-ai#7522: on host paths, a job reads what a job of another name compiled. The unit
/// includes a header of the checkout and one of an unpacked source, each by its full path.
fn renamed_jobs(local: &Local, root: &Path, tool: &Source, config: &CxxCache, cxx: &str) {
    let work = root.join("renamed");
    let made = work.join("made");
    fs::create_dir_all(made.join("dep-1")).unwrap();
    fs::write(made.join("dep-1/dep.h"), "#define DEP 1\n").unwrap();
    let tar = Command::new("tar")
        .args(["-czf", "dep.tar.gz", "dep-1"])
        .current_dir(&made)
        .status()
        .unwrap();
    assert!(tar.success());
    let bytes = fs::read(made.join("dep.tar.gz")).unwrap();
    let dep = Source {
        name: "dep".into(),
        url: "https://example.invalid/dep.tar.gz".into(),
        sha256: format!("{:x}", Sha256::digest(&bytes)),
    };
    let archives = crate::exec::source::archive_dir(&local.sources_dir()).unwrap();
    fs::write(archives.join(&dep.sha256), &bytes).unwrap();

    let tree = "e".repeat(40);
    let history = format!("{} {tree}\n", "a".repeat(40));
    let mut object = Vec::new();
    for (task, header, hits) in [
        ("task-1", 1, 0),
        ("a-longer-task-22", 1, 1),
        ("task-333", 2, 0),
    ] {
        let ws = super::store::tests::tree_workspace(&work, task);
        let (src, build) = (Path::new(&ws.src), Path::new(&ws.build));
        fs::create_dir(src.join("include")).unwrap();
        fs::create_dir(build.join("cpp")).unwrap();
        fs::write(
            src.join("include/value.h"),
            format!("#define VALUE {header}\ninline const char* header() {{ return __FILE__; }}\n"),
        )
        .unwrap();
        fs::write(
            src.join("unit.cpp"),
            "#include \"value.h\"\n#include <dep.h>\n\
             int f() { return VALUE + DEP + header()[0]; }\n",
        )
        .unwrap();
        let cancel = Cancel::default();
        let tools = local.ccache_tools(&ws, tool, build, &cancel).unwrap();
        let staged = local
            .plain_sources(&ws, std::slice::from_ref(&dep), build, &cancel)
            .unwrap();
        let mut store = local.store_for(&ws, "demo");
        if !object.is_empty() {
            store.seed = Some(store.select(&history).unwrap().unwrap());
        }
        let mut env = vec![("CXX".into(), cxx.into())];
        let seed = store.seed.as_ref();
        configure(config, Some(&tools), seed, &ws, "demo", &ws.tmp, &mut env);
        env.push(("SRC".into(), ws.src.clone()));
        env.push(("DEP".into(), staged[0].1.clone()));
        launch(
            &build.join("cpp"),
            env.clone(),
            r#"
                "$CXX" -g -I"$SRC/include" -isystem "$DEP/dep-1" -MD -MF unit.d \
                    -c "$SRC/unit.cpp" -o unit.o
            "#,
        );
        let counts = stats(&ws, &ws.tmp).unwrap();
        assert_eq!(
            (counts.hits, counts.misses, counts.uncacheable),
            (hits, 1 - hits, 0),
            "{task}"
        );
        // A program that finds its source by __FILE__ from another directory.
        fs::write(
            src.join("fixture.cpp"),
            "#include <stdio.h>\nint main() { return fopen(__FILE__, \"r\") ? 0 : 1; }\n",
        )
        .unwrap();
        let log = build.join("absolute.stats");
        env.push(("CCACHE_STATSLOG".into(), log.display().to_string()));
        launch(
            &build.join("cpp"),
            env,
            r#"
                "$CXX" -DHGL_AI_ABSOLUTE_PATHS -c "$SRC/fixture.cpp" -o fixture.o
                "$CXX" fixture.o -o fixture
                program=$PWD/fixture
                cd /
                "$program"
            "#,
        );
        let counts = parse(&fs::read(log).unwrap());
        assert_eq!((counts.hits, counts.misses), (0, 1), "{task}");
        let bytes = fs::read(build.join("cpp/unit.o")).unwrap();
        if object.is_empty() {
            object = bytes;
            store.publish(&ws, &tree, false).unwrap();
        } else {
            assert_eq!(bytes == object, hits == 1, "{task}");
        }
    }
    super::super::remove_dir(&work.join(".builder")).unwrap();
}

#[cfg(target_os = "linux")]
fn mounted_replay(local: &Local, root: &Path, source: &Source, config: &CxxCache, cxx: &str) {
    use crate::exec::mounts::Mounts;
    use std::os::unix::fs::PermissionsExt;

    let work = root.join("mounted");
    let tree = "d".repeat(40);
    let history = format!("{} {tree}\n", "a".repeat(40));
    let mut reference = Vec::new();
    let mut seed_namespace = String::new();
    // Two independent cold compiles prove byte equality even without a hit.
    // Then read the first job's sealed seed, changing one input at a time.
    for case in [
        "seed", "cold", "warm", "header", "flag", "compiler", "sdk", "repoint",
    ] {
        let ws = super::store::tests::tree_workspace(&work, case);
        let build = Path::new(&ws.build);
        let src = Path::new(&ws.src);
        // Keep the mounted name fixed. Only repoint changes the root,
        // and its header is byte-identical to the seed's.
        let sdk = work.join(if case == "repoint" {
            "sdk-v2"
        } else {
            "sdk-v1"
        });
        fs::create_dir_all(&sdk).unwrap();
        let header = if case == "header" { 2 } else { 1 };
        let api = if case == "sdk" { 2 } else { 1 };
        let flag = if case == "flag" { 2 } else { 1 };
        fs::write(src.join("v.h"), format!("#define V {header}\n")).unwrap();
        fs::write(sdk.join("api.h"), format!("#define API {api}\n")).unwrap();
        let driver = build.join("g++");
        let version = if case == "compiler" { 2 } else { 1 };
        fs::write(
            &driver,
            format!("#!/bin/sh\n# version {version}\nexec {cxx} \"$@\"\n"),
        )
        .unwrap();
        fs::set_permissions(&driver, fs::Permissions::from_mode(0o755)).unwrap();
        let count = if matches!(case, "seed" | "cold" | "warm") {
            198
        } else {
            1
        };
        for n in 1..=count {
            fs::write(
                src.join(format!("unit{n}.cpp")),
                format!(
                    "#include \"v.h\"\n#include <api.h>\nint f{n}() {{ return V + API + FLAG; }}\n"
                ),
            )
            .unwrap();
        }
        let mut store = local.store_for(&ws, "demo");
        if !matches!(case, "seed" | "cold") {
            store.seed = Some(store.select(&history).unwrap().unwrap());
        }
        let tools = local
            .ccache_tools(&ws, source, build, &Cancel::default())
            .unwrap();
        let sdk = sdk.display().to_string();
        let mut env = vec![
            ("CXX".into(), driver.display().to_string()),
            ("SDK".into(), sdk.clone()),
            ("SRC".into(), ws.src.clone()),
            ("FLAG".into(), flag.to_string()),
            ("COUNT".into(), count.to_string()),
        ];
        configure(
            config,
            Some(&tools),
            store.seed.as_ref(),
            &ws,
            "demo",
            &ws.tmp,
            &mut env,
        );
        let mounts = Mounts::new(&ws, std::iter::once(("demo".into(), sdk))).unwrap();
        mounts.map_environment(&mut env);
        let value = |key: &str| &env.iter().find(|(k, _)| k == key).unwrap().1;
        assert_eq!(value("SDK"), "/mnt/hgl/HGL_SDK_DEMO");
        let namespace = value("CCACHE_NAMESPACE");
        if case == "seed" {
            seed_namespace = namespace.clone();
        } else {
            assert_eq!(namespace != &seed_namespace, case == "repoint", "{case}");
        }
        let mut cmd = replay_shell();
        cmd.current_dir(build).envs(env).args([
            "-ec",
            r#"
                for n in $(seq "$COUNT"); do
                    "$CXX" -g "-DFLAG=$FLAG" -I"$SDK" -c "$SRC/unit$n.cpp" -o "$PWD/$n.o"
                done
                "#,
        ]);
        mounts.install(&mut cmd).unwrap();
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{case}: {out:?}");
        let counts = stats(&ws, &ws.tmp).unwrap();
        let hits = if case == "warm" { count } else { 0 };
        assert_eq!((counts.hits, counts.misses), (hits, count - hits), "{case}");
        if count == 198 {
            for n in 1..=count {
                let bytes = fs::read(build.join(format!("{n}.o"))).unwrap();
                if case == "seed" {
                    reference.push(bytes);
                } else {
                    assert_eq!(bytes, reference[n as usize - 1], "{case}: {n}");
                }
            }
        }
        if case == "seed" {
            store.publish(&ws, &tree, false).unwrap();
        }
    }
    super::super::remove_dir(&work.join(".builder")).unwrap();
}
