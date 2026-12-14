use super::*;
use std::process::Command;

// Simulate GCC subprogram selection even when testing on a Mac. The compiler
// would succeed if the launcher silently retried its first failure.
#[test]
fn gcc_tools_are_keyed_and_compiler_failure_is_final() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let launcher = publish(&root).unwrap();
    let tool = |name: &str, script: &str| {
        let path = root.join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    };
    let compiler = tool(
        "driver",
        r#"
        case "$1" in
            -print-prog-name=*) echo "$PWD/${1#*=}"; exit 0 ;;
        esac
        echo compile >> calls
        [ "$(wc -l < calls)" -gt 1 ] || exit 42
    "#,
    );
    tool("cc1plus", "exit 0");
    tool("as", "exit 0");
    let ccache = tool(
        "cache",
        r#"
        printf '%s' "$CCACHE_EXTRAFILES" > key
        exec "$@"
    "#,
    );
    for override_var in [None, Some("GCC_EXEC_PREFIX"), Some("COMPILER_PATH")] {
        let mut run = Command::new(&launcher);
        run.current_dir(&root)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HGL_AI_CXX_HOST", "linux")
            .env("CCACHE_STATSLOG", root.join(LOG))
            .env("HGL_AI_CCACHE", &ccache)
            .arg(&compiler)
            .args(["-c", "module.cpp"]);
        if let Some(key) = override_var {
            run.env(key, &root);
        }
        assert_eq!(run.status().unwrap().code(), Some(42));
        assert_eq!(fs::read_to_string(root.join("calls")).unwrap(), "compile\n");
        fs::remove_file(root.join("calls")).unwrap();
        let key = root.join("key");
        if override_var.is_none() {
            assert_eq!(
                fs::read_to_string(&key).unwrap(),
                format!("{0}/cc1plus:{0}/as", root.display())
            );
            fs::remove_file(key).unwrap();
        } else {
            assert!(!key.exists());
        }
    }
}

// A fixture publisher outside the checkout. Production builders never do this.
fn pin_snapshot(objects: &Path, archives: &Path) -> Source {
    let tar = Command::new("tar")
        .current_dir(objects)
        .env("COPYFILE_DISABLE", "1")
        .args(["-cf", "-"])
        .args(
            fs::read_dir(objects)
                .unwrap()
                .map(|e| e.unwrap().file_name()),
        )
        .output()
        .unwrap();
    assert!(tar.status.success());
    let sha256 = hex::encode(Sha256::digest(&tar.stdout));
    fs::write(archives.join(&sha256), tar.stdout).unwrap();
    Source {
        name: "snapshot".into(),
        url: "https://example.invalid/snapshot.tar".into(),
        sha256,
    }
}

#[test]
#[ignore = "requires the recipe's platform archive in HGL_AI_TEST_CCACHE_ARCHIVE and C++ compiler"]
fn cross_job_objects_follow_compiler_inputs() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let local = Local::new(root.join("lane"), Default::default(), Default::default());
    let recipe =
        crate::Recipe::parse(include_str!("../../../../../../recipes/hgl-compiler.toml")).unwrap();
    let (step, suffix) = if cfg!(target_os = "macos") {
        ("macos-sdk-plain", "pch")
    } else {
        ("sdk-plain", "gch")
    };
    let step = recipe.steps.iter().find(|s| s.name == step).unwrap();
    let mut config = step.cxx_cache.clone().unwrap();
    let source = recipe
        .sources
        .iter()
        .find(|s| s.name == config.source)
        .unwrap();
    let archive = std::env::var_os("HGL_AI_TEST_CCACHE_ARCHIVE").unwrap();
    let archives = crate::exec::source::archive_dir(&local.sources_dir()).unwrap();
    fs::copy(archive, archives.join(&source.sha256)).unwrap();
    let mut snapshot = None;
    for (i, (mode, header, flag, hits)) in [
        ("plain", 1, 1, 0),
        ("plain", 1, 1, 0), // the prior checkout cannot populate this cache
        ("plain", 1, 1, 1), // only a pinned seed crosses the boundary
        ("sanitize", 1, 1, 0),
        ("plain", 2, 1, 0),
        ("plain", 1, 2, 0),
        ("plain", 1, 1, 1),
    ]
    .into_iter()
    .enumerate()
    {
        let job = root.join(format!("job {i}"));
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
            .ccache_tools(&ws, source, snapshot.as_ref(), &job, &Cancel::default())
            .unwrap();
        assert!(tools.cache.starts_with(&job));
        config.mode = mode.into();
        let mut env = vec![("CXX".into(), step.env["CXX"].clone())];
        configure(&config, Some(&tools), &ws, &recipe.repo, &path, &mut env);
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
        let out = Command::new("/bin/sh")
            .current_dir(&work)
            .envs(env)
            .env("PCH", &pch)
            .env("SUFFIX", suffix)
            .env("FLAG", flag.to_string())
            .env("SOURCE_DATE_EPOCH", (946684800 + i).to_string())
            .arg("-ec")
            .arg(format!("{}{}{}", CHECK_TOOL, if cfg!(target_os = "macos") { APPLE_COMPILER } else { "" }, r#"
                set -- -std=c++23 -g "-DFLAG=$FLAG"
                "$CXX" "$@" -isystem system -x c++-header "$PCH" -o "$PCH.$SUFFIX"
                "$CXX" "$@" -isystem system -include "$PCH" -MD -MF module.d -c module.cpp -o module.o
                "$CXX" "$@" -MD -MF entry.d -c entry.cpp -o entry.o
                "$CXX" module.o entry.o -o demo
                "$HGL_AI_REAL_CXX" "$@" -isystem system -include "$PCH" -c module.cpp -o reference.o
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
            (counts.hits, counts.misses, counts.uncacheable),
            (hits, 1 - hits, 1),
            "job {i}: {}",
            fs::read_to_string(job.join(LOG)).unwrap()
        );
        if i == 1 {
            snapshot = Some(pin_snapshot(&tools.cache, &archives));
        }
    }
}
