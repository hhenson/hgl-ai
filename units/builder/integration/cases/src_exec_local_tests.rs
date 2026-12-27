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
