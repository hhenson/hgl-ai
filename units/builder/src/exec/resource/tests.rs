use super::*;
use crate::exec::ArtifactLimit;
use std::os::unix::fs::symlink;

const RECIPE: &str = r#"
repo = "sample"
[[step]]
name = "compile"
run = "true"
[[resource]]
name = "support_lib"
mode = "plain"
output = "out/lib"
platforms = ["linux"]
paths = ["lib/**"]
run.linux = "sh lib/build"
"#;

#[test]
fn producer_and_consumer_are_different_declarations() {
    let recipe = crate::Recipe::parse(RECIPE).unwrap();
    assert_eq!(recipe.resources.len(), 1);
    assert_eq!(
        recipe,
        crate::Recipe::parse(&toml::to_string(&recipe).unwrap()).unwrap()
    );
    for bad in [
        RECIPE.replace("out/lib", "../out"),
        RECIPE.replace("lib/**", "/lib"),
        RECIPE.replace("support_lib", "support-lib"),
        RECIPE.replace("sh lib/build", " "),
        RECIPE.replace("[\"linux\"]", "[]"),
        RECIPE.replace("[\"lib/**\"]", "[]"),
        format!(
            "{RECIPE}[[resource]]{}",
            RECIPE.split_once("[[resource]]").unwrap().1
        ),
    ] {
        assert!(crate::Recipe::parse(&bad).is_err(), "{bad}");
    }
    let tests =
        "repo='sample'\n[[step]]\nname='suite'\nrun='true'\nneeds=['resource:lib/plain','tool:cc']";
    assert!(crate::Recipe::parse(tests).is_err());
    let plan = crate::Recipe::test_plan(tests).unwrap();
    assert_eq!(plan.steps[0].needs, ["tool:cc"]);
    assert!(crate::Recipe::test_plan(&tests.replace("tool:cc", "resource:lib/debug")).is_err());
}

#[test]
fn sdk_prefixes_are_available_when_recipe_variables_expand() {
    let mut recipe = crate::Recipe::parse(RECIPE).unwrap();
    recipe
        .env
        .insert("LIB".into(), "${HGL_SDK_HGRAPH_SDKS}/lib".into());
    recipe
        .env
        .insert("TOOLS".into(), "$HGL_SDK_HGRAPH_DEPS/bin".into());
    let sdks = ResourceSdks {
        prefixes: [
            ("hgraph-sdks".into(), "sdks".into()),
            ("hgraph-deps".into(), "deps".into()),
        ]
        .into(),
        commits: None,
        readable: Vec::new(),
    };
    let path = Path::new(".");
    let env: std::collections::BTreeMap<_, _> = environment(&recipe, &sdks, path, path, path)
        .into_iter()
        .collect();
    assert_eq!(env["LIB"], "sdks/lib");
    assert_eq!(env["TOOLS"], "deps/bin");
}

#[test]
fn only_the_selected_bytes_and_modes_are_visible_and_hashed() {
    let root = tempfile::tempdir().unwrap();
    let input = root.path().join("lib");
    fs::write(&input, b"one").unwrap();
    let snap = || {
        let tmp = tempfile::tempdir().unwrap();
        let hash = snapshot(root.path(), tmp.path(), "lib\0", &Cancel::default()).unwrap();
        assert!(!tmp.path().join("other").exists());
        assert_eq!(
            fs::read(tmp.path().join("lib")).unwrap(),
            fs::read(&input).unwrap()
        );
        hash
    };
    let key = snap();
    fs::write(root.path().join("other"), b"outside").unwrap();
    assert_eq!(key, snap());
    fs::write(&input, b"two").unwrap();
    let changed = snap();
    assert_ne!(key, changed);
    fs::set_permissions(&input, fs::Permissions::from_mode(0o755)).unwrap();
    assert_ne!(changed, snap());
    symlink(root.path(), root.path().join("link")).unwrap();
    let tmp = tempfile::tempdir().unwrap();
    assert!(snapshot(root.path(), tmp.path(), "link/lib\0", &Cancel::default()).is_err());
}

#[test]
fn concurrent_miss_produces_once_and_damage_never_reaches_a_build() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("store");
    let key = "a".repeat(64);
    let both = std::sync::Barrier::new(2);
    let run = |name: &str| {
        let dest = root.path().join(name);
        both.wait();
        store::obtain(
            &store,
            &key,
            &dest,
            &ArtifactLimit::of(100),
            &Cancel::default(),
            |out| {
                fs::write(out, b"good")?;
                Ok(())
            },
        )
        .unwrap()
    };
    let (one, two) = std::thread::scope(|scope| {
        let first = scope.spawn(|| run("one"));
        (run("two"), first.join().unwrap())
    });
    assert_ne!(one.0, two.0);
    assert_eq!(one.1, two.1);
    let kept = store.join(&key).join("payload");
    fs::write(root.path().join("one"), b"edit").unwrap();
    assert_eq!(fs::read(&kept).unwrap(), b"good");
    assert_eq!(fs::read(root.path().join("two")).unwrap(), b"good");
    fs::remove_file(&kept).unwrap();
    fs::write(&kept, b"evil").unwrap();
    let next = root.path().join("next");
    let (made, sum) = store::obtain(
        &store,
        &key,
        &next,
        &ArtifactLimit::of(100),
        &Cancel::default(),
        |out| {
            fs::write(out, b"good")?;
            Ok(())
        },
    )
    .unwrap();
    assert!(made);
    assert_eq!(one.1, sum);
    assert_eq!(fs::read(next).unwrap(), b"good");
}

#[test]
fn failed_producer_leaves_no_entry_and_budget_discards_the_oldest_idle_copy() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("store");
    let dest = root.path().join("out");
    let cancel = Cancel::default();
    let keys = ["a", "b", "c"].map(|c| c.repeat(64));
    assert!(
        store::obtain(
            &store,
            &keys[0],
            &dest,
            &ArtifactLimit::of(8),
            &cancel,
            |_| anyhow::bail!("failed")
        )
        .is_err()
    );
    assert!(!store.join(&keys[0]).exists());
    let make = |i: usize| {
        store::obtain(
            &store,
            &keys[i],
            &dest,
            &ArtifactLimit::of(8),
            &cancel,
            |out| {
                fs::write(out, b"data")?;
                Ok(())
            },
        )
        .unwrap()
    };
    make(0);
    make(1);
    File::open(store.join(&keys[1]))
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH)
        .unwrap();
    make(2);
    assert!(store.join(&keys[0]).exists());
    assert!(!store.join(&keys[1]).exists());
    assert!(store.join(&keys[2]).exists());
}

#[test]
fn busy_cache_entries_do_not_cost_this_build_its_copy() {
    let root = tempfile::tempdir().unwrap();
    let store = root.path().join("store");
    let dest = root.path().join("out");
    let cancel = Cancel::default();
    let obtain = |key: &str, budget| {
        store::obtain(
            &store,
            key,
            &dest,
            &ArtifactLimit::of(budget),
            &cancel,
            |out| {
                fs::write(out, &key[..4])?;
                Ok(())
            },
        )
        .unwrap()
    };
    let [a, b, c] = ["a", "b", "c"].map(|s| s.repeat(64));
    obtain(&a, 8);
    let (_, original) = obtain(&b, 8);
    let hold = |key: &str| {
        crate::lock::FileLock::try_lock(&store.join(&key[..2]))
            .unwrap()
            .unwrap()
    };
    let busy_a = hold(&a);
    // The new limit can fit b, but a cannot be evicted yet.
    fs::remove_file(&dest).unwrap();
    assert_eq!(obtain(&b, 4), (false, original));
    assert_eq!(fs::read(&dest).unwrap(), b"bbbb");
    let busy_b = hold(&b);
    let (made, sum) = obtain(&c, 8);
    assert!(made);
    assert_eq!(sum, hex::encode(Sha256::digest(b"cccc")));
    assert_eq!(fs::read(&dest).unwrap(), b"cccc");
    assert!(!store.join(&c).exists());
    assert!(!store.join("pending-cc").exists());
    assert!(store.join(&a).exists() && store.join(&b).exists());
    drop((busy_a, busy_b));
    assert!(obtain(&c, 8).0);
    assert!(!obtain(&c, 8).0);
}

#[test]
fn tar_starts_at_output_and_refuses_links_and_excess_bytes() {
    let root = tempfile::tempdir().unwrap();
    let base = root.path();
    let dir = base.join("out");
    let tar = base.join("lib.tar");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("lib.a"), b"abc").unwrap();
    archive::pack(base, "out", &tar, 2048).unwrap();
    let bytes = fs::read(&tar).unwrap();
    let unpacked = base.join("unpacked");
    archive::unpack(&tar, &unpacked).unwrap();
    assert_eq!(fs::read(unpacked.join("lib.a")).unwrap(), b"abc");
    assert_eq!(bytes.len(), 2048);
    assert_eq!(&bytes[..6], b"lib.a\0");
    assert_eq!(&bytes[512..515], b"abc");
    assert!(archive::pack(base, "out", &tar, 2047).is_err());
    symlink(&dir, base.join("alias")).unwrap();
    assert!(archive::pack(base, "alias", &tar, 4096).is_err());
    symlink(&tar, dir.join("link")).unwrap();
    assert!(archive::pack(base, "out", &tar, 8192).is_err());
    fs::remove_file(dir.join("link")).unwrap();
    fs::hard_link(dir.join("lib.a"), base.join("linked")).unwrap();
    assert!(archive::pack(base, "out", &tar, 8192).is_err());
}

#[test]
fn pinned_inputs_and_build_needs_are_validated_together() {
    let recipe = RECIPE
        .replace(
            "paths = [\"lib/**\"]",
            "paths=[]\ngit='tool'\nlock='crate/Cargo.lock'",
        )
        .replace(
            "name = \"compile\"",
            "name='compile'\nneeds=['resource:support_lib/plain']",
        );
    assert!(crate::Recipe::parse(&recipe).is_err());
    let text = format!(
        "{recipe}\n[[git]]\nname='tool'\nrepo='example'\nrev='{}'\n",
        "a".repeat(40)
    );
    let parsed = crate::Recipe::parse(&text).unwrap();
    assert_eq!(
        parsed.steps[0].needs()[0].to_string(),
        "resource:support_lib/plain"
    );
    for invalid in [
        text.replace("crate/", "../"),
        text.replace("Cargo.lock", "Cargo.toml"),
        text.replace("support_lib/plain", "support_lib/other"),
        text.replace(
            "support_lib/plain",
            "support_lib/plain','resource:support_lib/plain",
        ),
        text.replace(&"a".repeat(40), "main"),
    ] {
        assert!(crate::Recipe::parse(&invalid).is_err(), "{invalid}");
    }
}

#[test]
fn smaller_live_budget_skips_retention_without_losing_the_build_copy() {
    let dir = tempfile::tempdir().unwrap();
    let budget = ArtifactLimit::of(100);
    let key = "a".repeat(64);
    let dest = dir.path().join("artifact");
    let store = dir.path().join("store");
    let (made, _) = store::obtain(&store, &key, &dest, &budget, &Cancel::default(), |out| {
        fs::write(out, b"tool")?;
        budget.set(3);
        Ok(())
    })
    .unwrap();
    assert!(made);
    assert_eq!(fs::read(dest).unwrap(), b"tool");
    assert!(!store.join(key).exists());
}
