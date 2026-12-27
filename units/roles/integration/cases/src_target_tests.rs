/// `checks change` calls it a refresh only where each file is on both sides.
#[cfg(feature = "integration")]
#[test]
fn the_kit_is_offered_with_locks_that_are_modified_and_none_that_comes_or_goes() {
    use crate::testing;
    let dir = tempfile::tempdir().unwrap();
    let git = testing::git(dir.path());
    let (_, seed) = testing::remote(&git, dir.path(), "demo");
    for unit in ["cap", "demo"] {
        std::fs::create_dir_all(seed.join("units").join(unit)).unwrap();
    }
    std::fs::create_dir(seed.join("kit")).unwrap();
    let commit = |file: &str, text: &str| testing::commit(&git, &seed, file, text, "change");
    commit("units/cap/unit.toml", HUB_ONLY);
    commit("units/cap/Cargo.lock", "old");
    commit("kit/Cargo.toml", "old");
    let main = commit("kit/Cargo.lock", "old");
    git.run(&seed, ["push", "--quiet", "origin", "main"])
        .unwrap();
    let trees = Trees::new(seed.clone(), git.clone());
    let kit = || {
        let ask = Ask::of(&trees, Some(&main)).unwrap();
        assert!(matches!(ask, Ask::Area("kit", _) | Ask::Units(_)));
        matches!(ask, Ask::Area(..))
    };
    commit("kit/Cargo.toml", "new");
    commit("units/cap/Cargo.lock", "new");
    assert!(kit());
    let before = commit("kit/Cargo.lock", "new");
    assert!(kit());
    commit("units/demo/Cargo.lock", "new");
    assert!(!kit(), "a lock was added");
    git.run(&seed, ["reset", "--quiet", "--hard", &before])
        .unwrap();
    git.run(&seed, ["rm", "--quiet", "units/cap/Cargo.lock"])
        .unwrap();
    let mut removed = testing::IDENTITY.to_vec();
    removed.extend(["commit", "--quiet", "-m", "remove"]);
    git.run(&seed, removed).unwrap();
    assert!(!kit(), "a lock was removed");
}

/// Both checks on one tree: what the prompt offers is what the ask takes (hgl-ai#3574).
#[cfg(feature = "integration")]
#[test]
fn a_directory_of_that_name_is_a_unit_in_neither_the_checkout_nor_its_commit() {
    use crate::testing;
    let dir = tempfile::tempdir().unwrap();
    let git = testing::git(dir.path());
    let (_, seed) = testing::remote(&git, dir.path(), "demo");
    let unit = seed.join("units/si");
    std::fs::create_dir_all(unit.join("unit.toml")).unwrap();
    let trees = Trees::new(seed.clone(), git.clone());
    let both = |file: &str| {
        let head = testing::commit(&git, &seed, file, HUB_ONLY, "change");
        let commit = !units_at(&trees, &head).unwrap().is_empty();
        (checkout_has_units(&seed).unwrap(), commit)
    };
    assert_eq!(both("units/si/unit.toml/file"), (false, false));
    assert!(matches!(Ask::of(&trees, None).unwrap(), Ask::Plain));
    assert!(Choice::new(None, None).unwrap().check(&trees).is_ok());
    std::fs::remove_dir_all(unit.join("unit.toml")).unwrap();
    assert_eq!(both("units/si/unit.toml"), (true, true));
}
