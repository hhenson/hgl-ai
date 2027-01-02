use super::*;

fn row(with: &[&str]) -> Row {
    Row {
        name: "democ".into(),
        unit: "demo".into(),
        step: "build".into(),
        file: "out/bin/democ".into(),
        with: with.iter().map(|w| (*w).to_owned()).collect(),
        max_age_hours: 72,
    }
}

#[test]
fn a_step_comes_with_all_that_it_needs_and_nothing_else() {
    let recipe = Recipe::parse(
        "repo='demo'\n\
         [[step]]\nname='generate'\nrun='true'\n\
         [[step]]\nname='lint'\nrun='true'\n\
         [[step]]\nname='library'\nrun='true'\nneeds=['step:generate','tool:cmake']\n\
         [[step]]\nname='build'\nrun='true'\nneeds=['step:library']\n",
    )
    .unwrap();
    let names = needed(&recipe, "build").unwrap();
    assert_eq!(
        names,
        ["build", "generate", "library"].map(String::from).into()
    );
    let error = needed(&recipe, "other").unwrap_err();
    assert_eq!(error.to_string(), "no step other for this platform");
}

#[test]
fn a_program_takes_its_file_and_whole_directories_by_their_own_names() {
    let mut step = StepSummary::new("build", StepStatus::Pass);
    step.artifacts = [
        "out/bin/democ",
        "out/bin/other",
        "out/lib/a",
        "out/lib/sub/b",
        "out/library",
    ]
    .map(|path| format!("artifacts/build/{path}"))
    .into();
    assert_eq!(taken(&row(&[]), &step).unwrap(), ["out/bin/democ"]);
    assert_eq!(
        taken(&row(&["out/lib", "out/lib/a"]), &step).unwrap(),
        ["out/bin/democ", "out/lib/a", "out/lib/sub/b"]
    );
    step.artifacts.truncate(2);
    let error = taken(&row(&["out/li"]), &step).unwrap_err();
    assert_eq!(
        error.to_string(),
        "step build made no artifact out/li, only: out/bin/democ, out/bin/other"
    );
    step.artifacts.remove(0);
    let error = taken(&row(&[]), &step).unwrap_err();
    assert_eq!(
        error.to_string(),
        "step build made no artifact out/bin/democ, only: out/bin/other"
    );
}

#[test]
fn a_prerequisite_of_other_platforms_alone_holds_up_nothing() {
    let mut recipe = Recipe::parse(
        "repo='demo'\n\
         [[step]]\nname='sign'\nrun='true'\nplatforms=['macos']\n\
         [[step]]\nname='build'\nrun='true'\nneeds=['step:sign']\n",
    )
    .unwrap();
    // As the preparation leaves it.
    recipe.steps.retain(|s| s.applies(Platform::Linux));
    assert_eq!(
        needed(&recipe, "build").unwrap(),
        ["build".to_owned()].into()
    );
    assert!(needed(&recipe, "sign").is_err());
}

#[test]
fn a_sweep_leaves_what_a_document_names_and_the_last_failed_log() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::new(root.path());
    let of = key("demo", "linux-x86_64", "democ").unwrap();
    assert_eq!(of, "demo.linux-x86_5f64.democ");
    // Each `_` takes three bytes in the key.
    let gone = key(&"_".repeat(90), "linux-x86_64", "gone").unwrap();
    assert!(gone.len() > 255);
    let built = |bytes: &[u8]| Built::of(root.path(), bytes);
    let (old, new) = (built(b"old"), built(b"new"));
    store.keep(&of, &old).unwrap();
    store.keep(&of, &new).unwrap();
    store.keep(&gone, &built(b"gone")).unwrap();
    let logs = root.path().join("logs");
    fs::create_dir(&logs).unwrap();
    store.log(&of, Some(&logs)).unwrap();
    let named = BTreeMap::from([(of.clone(), Some(new.digest.clone()))]);
    // One build still has its directory, and one was cut off.
    let live = built(b"live");
    let left = store.0.join(".pack-20261218-163500-4c2a19-left");
    fs::create_dir(&left).unwrap();
    store.sweep(&named).unwrap();
    assert!(!left.exists());
    assert!(store.has(&of, &new.digest) && !store.has(&of, &old.digest));
    assert!(store.dir(&of).join(LOG).is_dir());
    assert!(!store.dir(&gone).exists());
    store.keep(&of, &live).unwrap();
    assert!(store.has(&of, &live.digest));
    // Another host has the program now.
    store.sweep(&[(of.clone(), None)].into()).unwrap();
    assert!(!store.has(&of, &live.digest));
    // Changed bytes are not the program.
    store.keep(&of, &built(b"new")).unwrap();
    fs::write(store.path(&of, &new.digest).unwrap(), b"bad").unwrap();
    assert!(!store.has(&of, &new.digest));
    assert!(store.path(&of, "../other").is_err());
}

#[test]
fn a_tar_that_is_gone_is_not_kept() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::new(root.path());
    let of = key("demo", "linux-x86_64", "democ").unwrap();
    let built = Built::of(root.path(), b"bytes");
    fs::remove_file(built.dir.path().join(TAR)).unwrap();
    let error = store.keep(&of, &built).unwrap_err();
    assert_eq!(error.to_string(), "the tar of the program is gone");
}

#[test]
fn a_file_that_cannot_be_run_is_no_program() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::new(root.path());
    let from = root.path().join("artifacts");
    for file in ["out/bin/democ", "out/lib/core"] {
        let path = from.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "bytes").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    }
    let mut step = StepSummary::new("build", StepStatus::Pass);
    step.artifacts = [
        "artifacts/build/out/bin/democ".into(),
        "artifacts/build/out/lib/core".into(),
    ]
    .into();
    let row = row(&["out/lib"]);
    let id = "20261218-163500-4c2a19";
    let error = pack(&store, id, &row, &step, &from, 1 << 20, "b".repeat(40), 7)
        .err()
        .expect("it was taken");
    assert_eq!(
        error.to_string(),
        "out/bin/democ of step build is not executable"
    );

    fs::set_permissions(
        from.join("out/bin/democ"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let built = pack(&store, id, &row, &step, &from, 1 << 20, "b".repeat(40), 7).unwrap();
    let unpacked = root.path().join("unpacked");
    resource::untar(&built.dir.path().join(TAR), &unpacked).unwrap();
    let mode = fs::metadata(unpacked.join("out/bin/democ"))
        .unwrap()
        .permissions()
        .mode();
    assert_ne!(mode & 0o111, 0, "packed mode: {mode:o}");
    assert!(unpacked.join("out/lib/core").is_file());
}
