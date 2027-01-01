/// hgl-ai#1530 (macOS run 20261210-152025-29c7dc): a cleanup retried beside builds
/// pruned a clone while a checkout added a worktree to it, removing the empty
/// `worktrees` directory under the add. The cleanup prunes a clone only under its lock,
/// and skips one a checkout holds.
#[test]
#[cfg(feature = "integration")]
fn a_cleanup_prunes_no_clone_a_checkout_holds() {
    let fixture = tempfile::tempdir().unwrap();
    let local = Local::new(
        fixture.path().join("builder"),
        BTreeMap::new(),
        Git::default(),
    )
    .recorded_with(Method::Rlimit)
    .unwrap();
    let clone = local.clones_dir().join("demo");
    std::fs::create_dir_all(&clone).unwrap();
    let path = clone.display().to_string();
    assert!(local.git(&path, &["init", "--quiet", "--bare"]).unwrap().ok);
    // A worktree whose directory is gone: what a prune removes.
    let stale = clone.join("worktrees/gone");
    std::fs::create_dir_all(&stale).unwrap();
    let gone = fixture.path().join("gone/.git");
    std::fs::write(stale.join("gitdir"), format!("{}\n", gone.display())).unwrap();

    let checkout = local.lock_clone(&path).unwrap();
    local.clean_all(&Default::default()).unwrap();
    assert!(stale.is_dir(), "pruned under a checkout's lock");
    drop(checkout);
    local.clean_all(&Default::default()).unwrap();
    assert!(!clone.join("worktrees").exists(), "pruned once free");
}

#[test]
#[cfg(feature = "integration")]
fn confined_steps_drop_credentials_and_preserve_explicit_environment() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let tmp = cwd.join("tmp");
    std::fs::create_dir(&tmp).unwrap();
    let step = StepSpec {
        cxx_seed: None,
        limit_slice: false,
        track_profile: false,
        slice: Default::default(),
        scratch: None,
        name: "env".into(),
        cwd: ".".into(),
        env: vec![
            ("RECIPE_VAR".into(), "kept".into()),
            ("TMPDIR".into(), "wrong".into()),
        ],
        script: r#"set -e
test -z "${HGL_AI_HUB_CREDENTIAL+x}"
test -z "${CODEX_HOME+x}"
test "$RECIPE_VAR" = kept
test -n "$HOME"
test "$TMPDIR" = "$PWD/tmp"
test "$HGL_AI_RECORD" = 0123456789abcdef0123456789abcdef
touch "$TMPDIR/proof""#
            .into(),
        mem_bytes: 1 << 30,
        time: Duration::from_secs(10),
        address_limit: true,
        pooled: false,
        macos_debug: false,
        cargo: None,
    };
    // The recorded command's nonce reaches the step through `env -i` (BUILD-19).
    let nonce = "0123456789abcdef0123456789abcdef";
    let mut cmd = inherited_step(&step, &cwd, &tmp, Some(nonce), None, None).unwrap();
    cmd.env("HGL_AI_HUB_CREDENTIAL", "fixture")
        .env("CODEX_HOME", "fixture");
    assert!(cmd.status().unwrap().success());
    assert!(tmp.join("proof").is_file());
}

#[test]
#[cfg(all(feature = "integration", target_os = "linux"))]
fn step_and_parent_use_work_scratch_and_runner_scratch_is_removed() {
    if !crate::exec::mounts::require_private_mounts(
        "step_and_parent_use_work_scratch_and_runner_scratch_is_removed",
    ) {
        return;
    }
    let fixture = tempfile::tempdir().unwrap();
    let work = fixture.path().canonicalize().unwrap();
    let [src, build, tmp] = ["src", "build", "scratch"].map(|name| work.join(name));
    for dir in [&src, &build, &tmp] {
        std::fs::create_dir(dir).unwrap();
    }
    let ws = Workspace {
        src: src.display().to_string(),
        build: build.display().to_string(),
        tmp: tmp.display().to_string(),
        job: Some(work.display().to_string()),
        clone: None,
        base_sha: None,
        slot: true,
    };
    let local = Local::new(work.join("builder"), BTreeMap::new(), Git::default());
    let root = local.prepare_step_dirs(&ws, &[0]).unwrap();
    let scratch = crate::exec::step_tmp(&root, 0);
    let log = work.join("step.log");
    let home = build.join("cargo-home");
    std::fs::create_dir(&home).unwrap();
    let mut step = StepSpec {
        name: "scratch".into(),
        scratch: Some(scratch.clone()),
        cwd: ".".into(),
        env: crate::driver::build_env("scratch", &ws),
        script: r#"set -e
test "$(pwd -P)" = /mnt/hgl/src
test "$HGL_AI_SRC" = /mnt/hgl/src
test "$HGL_AI_BUILD_DIR" = /mnt/hgl/build
test "$CARGO_HOME" = "$HGL_AI_BUILD_DIR/cargo-home"
touch "$CARGO_HOME/proof"
echo "$HGL_AI_SRC/input.cc:7: error: from $HGL_AI_BUILD_DIR/output" >&2
printf 'child=%s\n' "$TMPDIR"
tr '\000' '\n' < "/proc/$PPID/environ" | sed -n 's/^TMPDIR=/parent=/p'
touch "$TMPDIR/proof"
"#
        .into(),
        mem_bytes: 1 << 30,
        time: Duration::from_secs(60),
        address_limit: false,
        pooled: false,
        macos_debug: false,
        cargo: Some(CargoPaths::Task { home: home.clone() }),
        track_profile: false,
        cxx_seed: None,
        limit_slice: false,
        slice: None,
    };
    let script = step.script.clone();
    for code in [0, 23] {
        step.script = format!("{script}exit {code}\n");
        let run = local.run_step(&ws, &step, &log, &Cancel::default());
        let output = std::fs::read_to_string(&log).unwrap();
        assert_eq!(run.exit, Some(code), "{run:?}\n{output}");
        assert!(home.join("proof").is_file());
        assert!(output.contains(&format!(
            "{}/input.cc:7: error: from {}/output",
            ws.src, ws.build
        )));
        assert!(!output.contains("/mnt/hgl/"));
        assert!(
            output
                .lines()
                .any(|line| line == format!("child={scratch}")),
            "{output}"
        );
        let parent = output
            .lines()
            .find_map(|line| line.strip_prefix("parent="))
            .unwrap();
        let parent = Path::new(parent);
        assert_eq!(parent.parent(), Some(tmp.as_path()), "{output}");
        assert!(!parent.exists(), "{output}");
    }
}

#[cfg(all(feature = "integration", target_os = "linux"))]
#[test]
fn concurrent_jobs_have_private_mounts() {
    use crate::exec::mounts::Mounts;
    use std::io::{BufRead, BufReader, Write};

    if !crate::exec::mounts::require_private_mounts("concurrent_jobs_have_private_mounts") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().canonicalize().unwrap();
    let mut children = Vec::new();
    for name in ["first", "second"] {
        let root = work.join(name);
        for sub in ["src", "build", "sdk"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
            std::fs::write(root.join(sub).join("id"), name).unwrap();
        }
        let ws = Workspace {
            src: root.join("src").display().to_string(),
            build: root.join("build").display().to_string(),
            tmp: root.join("tmp").display().to_string(),
            job: Some(root.display().to_string()),
            clone: None,
            base_sha: None,
            slot: true,
        };
        let alias = root.join("alias");
        std::os::unix::fs::symlink("/mnt", &alias).unwrap();
        let sdk = ("demo".into(), alias.display().to_string());
        let err = Mounts::new(&ws, std::iter::once(sdk.clone()))
            .err()
            .unwrap();
        assert!(err.to_string().contains("resolves to /mnt"), "{err}");
        let mut hidden = ws.clone();
        hidden.build = sdk.1.clone();
        let err = Mounts::new(&hidden, std::iter::empty()).err().unwrap();
        assert!(err.to_string().contains("resolves to /mnt"), "{err}");

        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(root.join("sdk"), &alias).unwrap();
        let mounts = Mounts::new(&ws, std::iter::once(sdk.clone())).unwrap();
        let host = format!("{}/id", sdk.1);
        let mut file = mounts.translate(&host);
        assert_eq!(file, "/mnt/hgl/HGL_SDK_DEMO/id");
        mounts.restore(&mut file);
        assert_eq!(file, host);
        let mut cmd = Command::new("/bin/sh");
        cmd.current_dir(&ws.src)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .env("JOB", name)
            .args([
                "-ec",
                r#"
                test "$(pwd -P)" = /mnt/hgl/src
                echo ready
                read go
                for p in src build HGL_SDK_DEMO; do
                    test "$(cat /mnt/hgl/$p/id)" = "$JOB"
                done
                echo "$JOB" > /mnt/hgl/build/out
                "#,
            ]);
        mounts.install(&mut cmd).unwrap();
        let mut child = cmd.spawn().unwrap();
        let mut ready = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut ready)
            .unwrap();
        assert_eq!(ready, "ready\n");
        children.push((child, root, name));
    }
    assert!(!Path::new("/mnt/hgl/build/id").exists());
    for (mut child, root, name) in children {
        child.stdin.take().unwrap().write_all(b"go\n").unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(
            std::fs::read_to_string(root.join("build/out")).unwrap(),
            format!("{name}\n")
        );
    }
}
