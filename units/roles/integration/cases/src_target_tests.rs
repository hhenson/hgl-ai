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

#[cfg(feature = "integration")]
#[test]
fn known_ready_targets_keep_platform_alternatives_from_the_prompt() {
    use crate::testing;
    let dir = tempfile::tempdir().unwrap();
    let git = testing::git(dir.path());
    let (_, seed) = testing::remote(&git, dir.path(), "demo");
    let targets = [
        ("demo", "units/demo/src/lib.rs"),
        ("kit", "kit/src/lib.rs"),
        ("contracts", "contracts/README.md"),
    ];
    let commit = |file: &str, text: &str| testing::commit(&git, &seed, file, text, "change");
    for (_, file) in targets {
        std::fs::create_dir_all(seed.join(file).parent().unwrap()).unwrap();
        commit(file, "");
    }
    let manifest = "units/demo/unit.toml";
    let main = commit(manifest, r#"platforms = ["linux-x86_64", "macos-arm64"]"#);
    git.run(&seed, ["push", "--quiet", "origin", "main"])
        .unwrap();
    let trees = Trees::new(seed.clone(), git.clone());
    let reset = || {
        git.run(&seed, ["reset", "--quiet", "--hard", &main])
            .unwrap();
    };
    let prompt = |local: &Platform| Ask::on(&trees, Some(&main), local.clone()).unwrap().text();
    let request = |text: &str, head: &str, local: &Platform| {
        let command = text
            .split('`')
            .find(|part| part.starts_with("hgl-ai note send --kind ready "))
            .unwrap();
        let args: Vec<_> = command.split_whitespace().collect();
        let flag = |name: &str| {
            args.windows(2)
                .find(|pair| pair[0] == name)
                .map(|pair| pair[1].to_owned())
        };
        Choice::new(flag("--unit"), flag("--platform"))
            .unwrap()
            .build(true, |unit| in_commit(&trees, head, unit), local)
            .unwrap()
    };
    for (unit, file) in targets {
        reset();
        let head = commit(file, "\n");
        for (local, platform, arch, other_platform, other_arch) in [
            ("linux-x86_64", "linux", "x86_64", "macos", "aarch64"),
            ("macos-arm64", "macos", "aarch64", "linux", "x86_64"),
        ] {
            let local = Platform::parse(local).unwrap();
            let text = prompt(&local);
            assert!(text.contains(&format!("The default is {local}")), "{text}");
            assert_eq!(
                request(&text, &head, &local),
                json!({
                    "unit": unit, "platform": platform, "arch": arch,
                    "ready_alternatives": [{"platform": other_platform, "arch": other_arch}]
                })
            );
            let pinned = text.replace(" --body-file -`", " --platform linux --body-file -`");
            assert_eq!(
                request(&pinned, &head, &local),
                json!({"unit": unit, "platform": "linux", "arch": "x86_64"})
            );
        }
    }
    reset();
    let head = commit(manifest, "platforms = ['linux-x86_64']");
    let local = Platform::parse("macos-arm64").unwrap();
    let text = prompt(&local);
    assert!(text.contains("The default is linux-x86_64"), "{text}");
    assert_eq!(
        request(&text, &head, &local),
        json!({"unit": "demo", "platform": "linux", "arch": "x86_64"})
    );
}

