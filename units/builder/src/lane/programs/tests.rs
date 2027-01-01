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
fn a_sweep_leaves_what_a_document_names_and_the_last_failed_log() {
    let root = tempfile::tempdir().unwrap();
    let store = Store::new(root.path());
    let of = key("demo", "linux-x86_64", "democ").unwrap();
    assert_eq!(of, "demo.linux-x86_5f64.democ");
    let gone = key("demo", "linux-x86_64", "gone").unwrap();
    let old = Built::of(root.path(), b"old");
    let new = Built::of(root.path(), b"new");
    for built in [&old, &new] {
        store.keep(&of, built).unwrap();
        store.keep(&gone, built).is_ok().then_some(()).unwrap();
    }
    let logs = root.path().join("logs");
    fs::create_dir(&logs).unwrap();
    store.log(&of, Some(&logs)).unwrap();
    let named = BTreeMap::from([(of.clone(), Some(new.digest.clone()))]);
    let staged = new.dir.path().to_owned();
    store.sweep(&named, true).unwrap();
    assert!(staged.exists());
    assert!(store.has(&of, &new.digest) && !store.has(&of, &old.digest));
    assert!(store.dir(&of).unwrap().join(LOG).is_dir());
    assert!(!store.dir(&gone).unwrap().exists());
    store.sweep(&named, false).unwrap();
    assert!(!staged.exists());
    // Another host has the program now.
    store.sweep(&[(of.clone(), None)].into(), false).unwrap();
    assert!(!store.has(&of, &new.digest));
    // Changed bytes are not the program.
    store.keep(&of, &Built::of(root.path(), b"new")).unwrap();
    fs::write(store.path(&of, &new.digest).unwrap(), b"bad").unwrap();
    assert!(!store.has(&of, &new.digest));
    for of in ["", ".new-a", "a/b", ".."] {
        assert!(store.dir(of).is_err(), "{of}");
    }
}
