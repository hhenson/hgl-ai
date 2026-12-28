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
    let mut step = StepSpec {
        name: "scratch".into(),
        scratch: Some(scratch.clone()),
        cwd: ".".into(),
        env: vec![("TMPDIR".into(), "wrong".into())],
        script: r#"set -e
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
        cargo: None,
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
