use super::*;
use crate::build::Platform;

/// The examples of `cmd.checks.change.v1` (hgl-ai#2686), each with its one target.
#[test]
fn the_answer_of_checks_change_names_one_target_or_none() {
    macro_rules! example {
        ($name:literal) => {
            include_str!(concat!(
                "../../../../../contracts/checks/cmd.checks.change.v1.examples/ok/",
                $name,
                ".json"
            ))
        };
    }
    for (example, target) in [
        (example!("one-unit"), Some("tree")),
        (example!("removes-a-unit"), Some("tree")),
        (example!("kit-dependencies-with-locks"), Some("kit")),
        (example!("kit-dependencies-and-source"), None),
        (example!("kit-and-the-rest"), None),
        (example!("nothing-changed"), None),
        (example!("two-units"), None),
        (example!("unit-and-contracts"), None),
        (example!("unit-name"), None),
    ] {
        let run: Value = serde_json::from_str(example).unwrap();
        let exit = run["exit"].as_i64().map(|code| code as i32);
        let found = primary(exit, &run["result"]);
        assert_eq!(found.as_deref().ok(), target, "{run}");
        // The exit and the areas count together.
        for exit in [None, Some(1), Some(3), Some(10)] {
            assert!(primary(exit, &run["result"]).is_err());
        }
    }
}

#[test]
fn areas_that_no_target_has_are_refused_also_with_exit_0() {
    let of = |areas: Value| primary(Some(0), &json!({"areas":areas}));
    for (areas, target) in [
        (json!(["contracts"]), "contracts"),
        (json!(["kit"]), "kit"),
        (json!(["other"]), "repository"),
        // The row of recipes and their examples (units/checks/one-area.tsv).
        (json!(["contracts", "other"]), "repository"),
    ] {
        assert_eq!(of(areas).unwrap(), target);
    }
    for areas in [
        Value::Null,
        json!("kit"),
        json!([]),
        json!([1]),
        json!(["units/a", "units/b"]),
        json!(["units/a", "other"]),
        json!(["units/a", "contracts"]),
        json!(["kit", "contracts"]),
        json!(["kit", "other"]),
        json!(["kit", "units/kit"]),
        json!(["units/kit"]),
        json!(["units/contracts"]),
        json!(["units/repository"]),
        json!(["units/"]),
        json!(["units/a/b"]),
        json!(["crates"]),
    ] {
        assert!(of(areas.clone()).is_err(), "{areas}");
    }
    let refused = json!({"areas":["kit"],"findings":[{"message":"two areas"}]});
    let why = primary(Some(3), &refused).unwrap_err().to_string();
    assert_eq!(why, "checks change refuses the change: two areas");
}

#[test]
fn library_areas_and_user_list_changes_are_targets() {
    let of = |areas: Value| targets_of(Some(0), &json!({"areas":areas}));
    let set = |items: &[&str]| -> BTreeSet<String> { items.iter().map(|s| (*s).into()).collect() };

    let single = of(json!(["libs/recipe"])).unwrap();
    assert_eq!(single.units, set(&["recipe"]));
    assert_eq!(single.libs, set(&["recipe"]));

    let unit_edits_lib = of(json!(["units/builder", "libs/recipe"])).unwrap();
    assert_eq!(unit_edits_lib.units, set(&["builder", "recipe"]));
    assert_eq!(unit_edits_lib.libs, set(&["recipe"]));

    let lib_edits_lib = of(json!(["libs/engine", "libs/recipe"])).unwrap();
    assert_eq!(lib_edits_lib.units, set(&["engine", "recipe"]));
    assert_eq!(lib_edits_lib.libs, set(&["engine", "recipe"]));

    let kit_with_locks = of(json!(["kit", "units/a", "libs/recipe"])).unwrap();
    assert_eq!(kit_with_locks.units, set(&["kit"]));
    assert!(kit_with_locks.libs.is_empty());

    for bad in [
        json!(["libs/kit"]),
        json!(["libs/contracts"]),
        json!(["libs/repository"]),
        json!(["libs/"]),
        json!(["libs/a/b"]),
        json!(["libs/recipe", "other"]),
        json!(["libs/recipe", "contracts"]),
        json!(["units/recipe", "libs/recipe"]),
        json!(["units/a", "units/b", "libs/recipe"]),
        json!(["kit", "libs/kit"]),
    ] {
        assert!(of(bad.clone()).is_err(), "{bad}");
    }
}

#[test]
fn lib_manifest_blobs_preserve_mode_only_and_non_blob_changes() {
    let manifest = "libs/recipe/lib.toml";
    let base_toml = "name = 'recipe'\nusers = []\n";
    let tree_toml = "name = 'recipe'\nusers = ['builder']\n";

    // Content edit populates both sides with the real manifest text.
    let mut edited = json!({
        "base": {manifest: "before", "units/builder/Cargo.toml": "before"},
        "tree": {manifest: "after", "units/builder/Cargo.toml": "after"},
    });
    apply_lib_manifests("base", "tree", &mut edited, |rev, _| {
        Ok(Some(
            if rev == "base" { base_toml } else { tree_toml }.into(),
        ))
    })
    .unwrap();
    assert_eq!(edited["base"][manifest], base_toml);
    assert_eq!(edited["tree"][manifest], tree_toml);
    assert_eq!(edited["base"]["units/builder/Cargo.toml"], "before");
    assert_eq!(edited["tree"]["units/builder/Cargo.toml"], "after");

    // Mode-only change (identical blob text) keeps distinct placeholders so the path stays touched.
    let mut mode_only = json!({"base": {manifest: "before"}, "tree": {manifest: "after"}});
    apply_lib_manifests("base", "tree", &mut mode_only, |_, _| {
        Ok(Some(base_toml.into()))
    })
    .unwrap();
    assert_eq!(mode_only["base"][manifest], "before");
    assert_eq!(mode_only["tree"][manifest], "after");

    // Unreadable non-blob (e.g. gitlink/submodule) keeps placeholders without erroring.
    let mut gitlink = json!({"base": {manifest: "before"}, "tree": {manifest: "after"}});
    apply_lib_manifests("base", "tree", &mut gitlink, |rev, _| {
        Ok((rev == "base").then(|| base_toml.into()))
    })
    .unwrap();
    assert_eq!(gitlink["base"][manifest], "before");
    assert_eq!(gitlink["tree"][manifest], "after");

    // Added manifest populates tree blob when readable, and keeps placeholder when not.
    let mut added = json!({"base": {}, "tree": {manifest: "after"}});
    apply_lib_manifests("base", "tree", &mut added, |_, _| {
        Ok(Some(tree_toml.into()))
    })
    .unwrap();
    assert_eq!(added["tree"][manifest], tree_toml);

    let mut added_link = json!({"base": {}, "tree": {manifest: "after"}});
    apply_lib_manifests("base", "tree", &mut added_link, |_, _| Ok(None)).unwrap();
    assert_eq!(added_link["tree"][manifest], "after");
}

fn files(paths: &[&str]) -> Files {
    let file = ("100644".to_owned(), "a".repeat(40));
    paths.iter().map(|p| ((*p).into(), file.clone())).collect()
}

#[test]
fn a_step_names_no_file_that_its_plan_does_not_hold() {
    let own = files(&["pack.sh", "sub/run", "Cargo.toml", "src/main.rs"]);
    let named = |cwd: &str, run: &str, plan: &[&str]| {
        let step = json!({"name":"a","cwd":cwd,"run":run});
        let step: Step = serde_json::from_value(step).unwrap();
        unreviewed(&[step], &own, &files(plan)).map(|(_, path)| path.to_owned())
    };
    for (cwd, run, path) in [
        (".", "sh pack.sh", "pack.sh"),
        (".", "sh ./pack.sh --fast", "pack.sh"),
        (".", "set -e;(. \"./pack.sh\")", "pack.sh"),
        (".", "X=pack.sh true", "pack.sh"),
        (".", "sub/run", "sub/run"),
        ("sub", "./run", "sub/run"),
        ("sub", "../pack.sh", "pack.sh"),
    ] {
        assert_eq!(named(cwd, run, &[]).as_deref(), Some(path), "{run}");
        assert_eq!(named(cwd, run, &[path]), None, "{run}");
    }
    for run in ["cargo build --tests", "sh other.sh", "cd sub"] {
        assert_eq!(named(".", run, &[]), None, "{run}");
    }
}

/// The tester gives a step Unix sockets on Linux only, and only where it asks for them.
#[test]
fn the_kits_suites_with_a_service_manager_have_sockets_on_linux() {
    let plan = include_str!("../../../plans/hgl-ai/kit/tests.toml");
    let plan: toml::Value = toml::from_str(plan).unwrap();
    let mut with = Vec::new();
    for step in plan["step"].as_array().unwrap() {
        if step.get("sockets").and_then(|s| s.as_bool()) == Some(true) {
            assert_eq!(step["platforms"], toml::Value::from(vec!["linux"]));
            with.push(step["name"].as_str().unwrap());
        }
    }
    assert_eq!(with, ["unit", "sample-unit", "proc"]);
}

/// The two plans as they are here, by the rules that a build holds them to.
#[test]
fn the_plans_of_the_kit_and_the_contracts_build_and_run_whole_suites() {
    macro_rules! plan {
        ($unit:literal) => {
            [
                include_str!(concat!("../../../plans/hgl-ai/", $unit, "/recipe.toml")),
                include_str!(concat!("../../../plans/hgl-ai/", $unit, "/tests.toml")),
            ]
        };
    }
    let suite = [
        "./hgl_ai_kit",
        "tests/contracts",
        "tests/harness",
        "tests/command_main",
        "tests/sample_unit",
        "tests/nats",
        "tests/proc",
    ];
    for (unit, texts, programs) in [
        (KIT, plan!("kit"), &suite[..]),
        (CONTRACTS, plan!("contracts"), &["tests/contracts"][..]),
    ] {
        let [recipe, tests] = texts.map(|text| Recipe::parse(text).unwrap());
        for file in [&recipe, &tests] {
            assert_eq!(
                (file.repo.as_str(), file.unit.as_deref()),
                ("hgl-ai", Some(unit))
            );
            assert!(file.left_out.is_empty() && file.release.is_none());
            for step in &file.steps {
                assert!(step.on.is_none() && step.paths.is_none() && step.arch.is_none());
                let cwd = match step.name.trim_end_matches("-macos") {
                    "unit" => "tests",
                    _ => ".",
                };
                assert_eq!(step.cwd, cwd, "{}", step.name);
            }
        }
        let run = |step: &Step| match &step.run {
            Run::One(run) => run.clone(),
            Run::PerPlatform(_) => panic!("{} differs by platform", step.name),
        };
        // Each step of the build is Cargo's own, and no script of the kit's.
        assert!(recipe.steps.iter().all(|s| run(s).starts_with("cargo ")));
        assert!(recipe.steps.iter().all(|s| s.platforms.is_none()));
        for platform in [Platform::Linux, Platform::Macos] {
            let here = tests.steps.iter().filter(|s| s.applies(platform));
            assert_eq!(here.map(run).collect::<Vec<_>>(), programs, "{platform:?}");
        }
    }
}

/// The plan of each first unit as it is here: each step runs on each of its platforms, and
/// the unit's files that a step names are in the plan.
#[test]
fn the_plan_of_each_first_unit_leaves_out_no_step_and_holds_what_its_steps_name() {
    macro_rules! plan {
        ($unit:literal, $programs:expr) => {
            (
                $unit,
                include_str!(concat!("../../../plans/hgl-ai/", $unit, "/recipe.toml")),
                include_str!(concat!("../../../plans/hgl-ai/", $unit, "/tests.toml")),
                include_str!(concat!("../../../plans/hgl-ai/", $unit, "/unit.toml")),
                include_str!(concat!("../../../plans/hgl-ai/", $unit, "/pack.sh")),
                $programs,
            )
        };
    }
    let plan = files(&["pack.sh", "recipe.toml", "tests.toml", "unit.toml"]);
    let own = files(&[
        "Cargo.lock",
        "Cargo.toml",
        "README.md",
        "build.rs",
        "pack.sh",
        "recipe.toml",
        "src/lib.rs",
        "src/main.rs",
        "tests.toml",
        "tests/contracts.rs",
        "integration/integration.rs",
        "tests/unit.rs",
        "unit.toml",
    ]);
    for (unit, recipe, tests, manifest, pack, expected) in [
        plan!(
            "scheduler",
            &["tests/hgl_ai_scheduler", "tests/contracts",][..]
        ),
        plan!("slack", &["tests/hgl_ai_slack", "tests/contracts"][..]),
        plan!(
            "watcher",
            &["tests/hgl_ai_watcher", "tests/unit", "tests/contracts",][..]
        ),
    ] {
        assert!(pack.starts_with("#!/bin/sh\n"), "{unit}");
        let manifest: toml::Value = toml::from_str(manifest).unwrap();
        assert_eq!(manifest["name"].as_str(), Some(unit));
        assert!(!manifest["platforms"].as_array().unwrap().is_empty());
        let [recipe, tests] = [recipe, tests].map(|text| Recipe::parse(text).unwrap());
        for file in [&recipe, &tests] {
            assert_eq!(
                (file.repo.as_str(), file.unit.as_deref()),
                ("hgl-ai", Some(unit))
            );
            assert!(file.left_out.is_empty() && file.release.is_none());
            for step in &file.steps {
                assert!(
                    step.on.is_none() && step.paths.is_none(),
                    "{unit}: {}",
                    step.name
                );
                assert!(
                    step.platforms.is_none() && step.arch.is_none(),
                    "{unit}: {}",
                    step.name
                );
            }
            assert_eq!(unreviewed(&file.steps, &own, &plan), None, "{unit}");
        }
        let named = unreviewed(&recipe.steps, &own, &files(&[]));
        assert_eq!(named, Some(("compile".into(), "pack.sh")), "{unit}");
        let programs = tests.steps.iter().map(|step| match &step.run {
            Run::One(run) => run.as_str(),
            Run::PerPlatform(_) => panic!("{unit}: {} differs by platform", step.name),
        });
        assert_eq!(programs.collect::<Vec<_>>(), expected, "{unit}");
    }
}

#[test]
fn the_plan_of_seat_kimi_leaves_out_no_step_and_holds_what_its_steps_name() {
    let recipe = include_str!("../../../plans/hgl-ai/seat-kimi/recipe.toml");
    let tests = include_str!("../../../plans/hgl-ai/seat-kimi/tests.toml");
    let manifest = include_str!("../../../plans/hgl-ai/seat-kimi/unit.toml");
    assert!(!include_str!("../../../plans/hgl-ai/seat-kimi/pack.sh").is_empty());
    let manifest: toml::Value = toml::from_str(manifest).unwrap();
    assert_eq!(manifest["name"].as_str(), Some("seat-kimi"));
    let platforms = toml::Value::from(vec!["linux-x86_64", "macos-arm64"]);
    assert_eq!(manifest["platforms"], platforms);
    assert_eq!(manifest["provides"].as_array().unwrap().len(), 9);
    assert!(manifest["consumes"].as_array().unwrap().is_empty());
    assert!(manifest["commands"].as_array().unwrap().is_empty());
    let plan = files(&["pack.sh", "recipe.toml", "tests.toml", "unit.toml"]);
    let own = files(&[
        "Cargo.lock",
        "Cargo.toml",
        "README.md",
        "build.rs",
        "pack.sh",
        "recipe.toml",
        "src/lib.rs",
        "src/main.rs",
        "tests.toml",
        "integration/seat.rs",
        "tests/stand-in/kimi",
        "unit.toml",
    ]);
    for text in [recipe, tests] {
        let file = Recipe::parse(text).unwrap();
        assert_eq!(
            (file.repo.as_str(), file.unit.as_deref()),
            ("hgl-ai", Some("seat-kimi"))
        );
        assert!(file.left_out.is_empty() && file.release.is_none());
        for step in &file.steps {
            assert!(step.on.is_none() && step.paths.is_none(), "{}", step.name);
            assert!(
                step.platforms.is_none() && step.arch.is_none(),
                "{}",
                step.name
            );
        }
        assert_eq!(unreviewed(&file.steps, &own, &plan), None);
    }
    let recipe = Recipe::parse(recipe).unwrap();
    let named = unreviewed(&recipe.steps, &own, &files(&[]));
    assert_eq!(named, Some(("compile".into(), "pack.sh")));
    let tests = Recipe::parse(tests).unwrap();
    let run = |step: &Step| match &step.run {
        Run::One(run) => run.clone(),
        Run::PerPlatform(_) => panic!("{} differs by platform", step.name),
    };
    let runs: Vec<_> = tests.steps.iter().map(run).collect();
    assert_eq!(runs, ["tests/hgl_ai_seat_kimi"]);
}
