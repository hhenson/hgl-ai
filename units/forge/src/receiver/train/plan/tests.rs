use super::*;

const BUILD_TEXT: &str = "repo='demo'\nunit='demo'\n[[step]]\nname='compile'\nrun='true'";
const TEST_TEXT: &str = "repo='demo'\nunit='demo'\n[[step]]\nname='unit'\nrun='true'";

pub(in crate::receiver::train) fn test_rev() -> u64 {
    revision(TEST_TEXT)
}

pub(in crate::receiver::train) fn demo() -> Plans {
    Plans(BTreeMap::from([(
        "demo".into(),
        Unit {
            build: Recipe::parse(
                &format!("{BUILD_TEXT}\n[[step]]\nname='nightly'\nrun='true'\non=['nightly']"),
                BUILD,
            )
            .unwrap(),
            tests: Recipe::parse(TEST_TEXT, TESTS).unwrap(),
            test_rev: test_rev(),
            nightly: false,
            judged: false,
        },
    )]))
}

use serde_json::json;

pub(in crate::receiver::train) const RELEASE: &str = r#"
repo = "demo"
unit = "repository"
[release]
paths = ["cuts"]
steps = ["night"]
[[step]]
name = "night"
run = "tests/night"
on = ["nightly"]
[[step]]
name = "day"
run = "tests/day"
on = ["pull-request"]
[[step]]
name = "apple"
run.macos = "tests/apple"
arch = ["aarch64"]
"#;

fn whole() -> Pass {
    Pass {
        unit: REPOSITORY.into(),
        platform: "linux-x86_64".into(),
        build: 1,
        verdict: 2,
    }
}

fn change(root: &mut Root, path: &str) -> Result<()> {
    root.observe(&BTreeSet::from([path.to_owned()]))
}

#[test]
fn a_gate_requires_train_build_and_test_steps_to_run() {
    let build = format!("{BUILD_TEXT}\non=['train']");
    let tests = RELEASE.replace("pull-request", "train");
    let unit = Unit {
        build: Recipe::parse(&build, BUILD).unwrap(),
        tests: Recipe::parse(&tests, TESTS).unwrap(),
        test_rev: revision(&tests),
        nightly: false,
        judged: false,
    };
    let plan = json!([{"name":"night","trigger_skip":"trigger-mismatch"},{"name":"day"}]);
    let build = json!({
        "asked":{"request":{"body":{"full":true}}},
        "compared":"M",
        "test_plan":plan,
        "steps":[{"name":"compile","status":"pass"},{"name":"pack","status":"pass"}]
    });
    let run = json!({
        "full":true,
        "recipe_rev":unit.test_rev,
        "test_plan":plan,
        "steps":[{"name":"night","status":"skipped","trigger_skip":"trigger-mismatch"},
                 {"name":"day","status":"pass"}]
    });
    for (kind, doc, index) in [(Kind::Build, build, 0), (Kind::Run, run, 1)] {
        let verify = |doc: &Value| unit.check(&whole(), kind, doc, "M");
        verify(&doc).unwrap();

        let mut skipped = doc.clone();
        skipped["steps"][index]["status"] = json!("skipped");
        skipped["steps"][index]["trigger_skip"] = json!("trigger-mismatch");
        assert!(verify(&skipped).is_err());
        skipped["steps"][index]["left_for"] = json!("train");
        assert!(verify(&skipped).is_err());

        let mut deferred = doc;
        deferred["test_plan"][0]["left_for"] = json!("train");
        assert!(verify(&deferred).is_err());
    }
}

#[test]
fn release_paths_are_components_and_mixed_triggers_need_separate_gates() {
    let fresh = || Root {
        tests: Some((Recipe::parse(RELEASE, TESTS).unwrap(), revision(RELEASE))),
        stacked: true,
        nightly: None,
    };
    let mut root = fresh();
    change(&mut root, "cutsets/one").unwrap();
    assert_eq!(root.nightly, Some(false));
    assert!(change(&mut root, "cuts").is_err());
    let mut root = fresh();
    change(&mut root, "cuts/one").unwrap();
    change(&mut root, "cuts/one").unwrap();
    assert_eq!(root.nightly, Some(true));
    assert!(change(&mut root, "docs/a").is_err());
    for name in ["recipe.toml", "tests.toml"] {
        assert!(change(&mut fresh(), name).is_err());
    }
    for bad in [
        RELEASE.replace("cuts", "cuts/**"),
        RELEASE.replace("cuts", "../cuts"),
        RELEASE.replace("steps = [\"night\"]", "steps = [\"day\"]"),
        RELEASE.replace("name = \"day\"", "name = \"night\""),
        RELEASE.replace("aarch64", "arm64"),
        RELEASE.replace("run = \"tests/night\"", "run.linux = \"tests/night\""),
    ] {
        assert!(Recipe::parse(&bad, TESTS).is_err());
    }
}

#[test]
fn a_reverted_cut_needs_the_nightly_plan_and_the_actual_nightly_results() {
    let unit = Unit {
        build: Recipe::parse(
            &BUILD_TEXT.replace("unit='demo'", "unit='repository'"),
            BUILD,
        )
        .unwrap(),
        tests: Recipe::parse(RELEASE, TESTS).unwrap(),
        test_rev: revision(RELEASE),
        nightly: true,
        judged: true,
    };
    let plan = json!([{"name":"night"},{"name":"day","trigger_skip":"trigger-mismatch"}]);
    // Independent SHA-256 of the literal bytes, including the final newline.
    let mut run = json!({"full":true,"recipe_rev":3_298_850_362_526_352_947u64,"test_plan":plan,"steps":[
        {"name":"night","status":"pass"},
        {"name":"day","status":"skipped","trigger_skip":"trigger-mismatch"}
    ]});
    let mut pass = whole();
    unit.check(&pass, Kind::Run, &run, "M").unwrap();
    for (path, value) in [
        ("/recipe_rev", json!(1)),
        ("/steps/0/status", json!("skipped")),
        ("/steps/1/name", json!("night")),
        ("/test_plan/1/trigger_skip", json!("main-only")),
        ("/test_plan/0/name", json!("day")),
        ("/full", json!(false)),
    ] {
        let mut wrong = run.clone();
        *wrong.pointer_mut(path).unwrap() = value;
        assert!(unit.check(&pass, Kind::Run, &wrong, "M").is_err(), "{path}");
    }
    let mut pr = run.clone();
    pr["test_plan"] = json!([{"name":"night","trigger_skip":"trigger-mismatch"},{"name":"day"}]);
    pr["steps"] = json!([{"name":"night","status":"skipped","trigger_skip":"trigger-mismatch"},{"name":"day","status":"pass"}]);
    assert!(unit.check(&pass, Kind::Run, &pr, "M").is_err());
    pass.platform = "macos-arm64".into();
    assert!(unit.check(&pass, Kind::Run, &run, "M").is_err());
    run["test_plan"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"apple"}));
    run["steps"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"apple","status":"pass"}));
    unit.check(&pass, Kind::Run, &run, "M").unwrap();
}

#[test]
fn a_path_filter_cannot_hide_build_work_or_test_work_at_the_tip() {
    let unit = Unit {
        build: Recipe::parse(
            "repo='demo'\n[[step]]\nname='compile'\nrun='make'\npaths=['src/**']",
            BUILD,
        )
        .unwrap(),
        tests: Recipe::parse(RELEASE, TESTS).unwrap(),
        test_rev: revision(RELEASE),
        nightly: false,
        judged: true,
    };
    let names = [
        "compile",
        "checks-change",
        "checks-contracts",
        "checks-units",
        "checks-literals",
        "pack",
    ];
    let mut doc = json!({
        "asked":{"request":{"body":{"full":true}}},
        "compared":"M",
        "test_plan":[{"name":"night","trigger_skip":"trigger-mismatch"},{"name":"day"}],
        "steps":names.map(|name|json!({"name":name,"status":"pass"}))
    });
    doc["steps"][0]["selection"] = json!("full");
    let verify = |v: &Value| unit.check(&whole(), Kind::Build, v, "M");
    verify(&doc).unwrap();
    for index in 0..names.len() {
        let mut wrong = doc.clone();
        wrong["steps"].as_array_mut().unwrap().remove(index);
        assert!(verify(&wrong).is_err());
    }
    let mut wrong = doc.clone();
    wrong["steps"][0] = json!({"name":"compile","status":"skipped","selection":"unrelated"});
    assert!(verify(&wrong).is_err());
    let mut wrong = doc.clone();
    wrong["test_plan"][1]["selection"] = json!("unrelated");
    assert!(verify(&wrong).is_err());
    let mut wrong = doc.clone();
    wrong["steps"][0]["selection"] = json!("nightly");
    assert!(verify(&wrong).is_err());
    let mut wrong = doc.clone();
    wrong["compared"] = json!("other");
    assert!(verify(&wrong).is_err());
    doc["asked"]["request"]["body"]["full"] = json!(false);
    assert!(verify(&doc).is_err());
}

#[test]
fn synthetic_packing_cannot_stand_in_for_a_required_command() {
    let build = "repo='demo'\nunit='repository'\n[[step]]\nname='compile'\nrun='make'\n\
                 [[step]]\nname='pack'\nrun='ship'\non=['nightly']";
    let tests = "repo='demo'\nunit='repository'\n[release]\npaths=['cuts']\nsteps=['smoke']\n\
                 [[step]]\nname='smoke'\nrun='test'";
    let mut unit = Unit {
        build: Recipe::parse(build, BUILD).unwrap(),
        tests: Recipe::parse(tests, TESTS).unwrap(),
        test_rev: revision(tests),
        nightly: true,
        judged: false,
    };
    let mut doc = json!({
        "asked":{"request":{"body":{"full":true}}}, "compared":"M",
        "test_plan":[{"name":"smoke"}],
        "steps":[{"name":"compile","status":"pass"},{"name":"pack","status":"pass"}]
    });
    let pass = whole();
    assert!(unit.check(&pass, Kind::Build, &doc, "M").is_err());
    doc["steps"][1]["index"] = json!(1);
    assert!(unit.check(&pass, Kind::Build, &doc, "M").is_err());
    doc["steps"][1]["index"] = json!(2);
    unit.check(&pass, Kind::Build, &doc, "M").unwrap();
    doc["steps"][1].as_object_mut().unwrap().remove("index");
    unit.nightly = false;
    unit.check(&pass, Kind::Build, &doc, "M").unwrap();

    // Both links touched a cut that is absent from the final diff. A PR
    // command would run at index 2, but nightly requires synthetic packing.
    unit.nightly = true;
    for recipe in [
        build.replace("nightly", "pull-request"),
        build.replace("on=['nightly']", "platforms=['macos']"),
        build
            .split("[[step]]\nname='pack'")
            .next()
            .unwrap()
            .to_string(),
    ] {
        unit.build = Recipe::parse(&recipe, BUILD).unwrap();
        unit.check(&pass, Kind::Build, &doc, "M").unwrap();
        doc["steps"][1]["index"] = json!(2);
        assert!(unit.check(&pass, Kind::Build, &doc, "M").is_err());
        doc["steps"][1].as_object_mut().unwrap().remove("index");
    }
    unit.nightly = false;
    let pass = Pass {
        unit: "demo".into(),
        ..pass
    };
    doc.as_object_mut().unwrap().remove("compared");
    doc.as_object_mut().unwrap().remove("test_plan");
    doc["steps"][1] = json!({"name":"pack","status":"skipped","trigger_skip":"trigger-mismatch"});
    unit.build = Recipe::parse(&build.replace("repository", "demo"), BUILD).unwrap();
    unit.tests = Recipe::parse(TEST_TEXT, TESTS).unwrap();
    assert_eq!(
        unit.check(&pass, Kind::Build, &doc, "M")
            .unwrap_err()
            .to_string(),
        "unit packing was skipped"
    );
}

pub(in crate::receiver::train) const KEPT_BUILD: &str = "repo='demo-whole'
unit='repository'
[[step]]
name='compile'
paths=['src']
run='true'
[[step]]
name='lint'
run='true'
[[step]]
name='publish'
on=['main']
run='true'
[[step]]
name='pack'
run='true'";

pub(in crate::receiver::train) const KEPT_TESTS: &str = "repo='demo-whole'
unit='repository'
[[step]]
name='unit'
run='true'
[[step]]
name='night'
on=['nightly']
run='true'";

const UNIT_TESTS: &str = "repo='demo'
unit='builder'
[[step]]
name='contract'
run='true'
[[step]]
name='crate-lists'
run='true'";

pub(in crate::receiver::train) fn kept_rev(repository: bool) -> u64 {
    revision(if repository { KEPT_TESTS } else { UNIT_TESTS })
}

pub(in crate::receiver::train) fn kept(repository: bool) -> Plans {
    if repository {
        let mut root = Root::repository(KEPT_TESTS, false).unwrap();
        root.observe(&BTreeSet::new()).unwrap();
        return root
            .full_repository("demo-whole", KEPT_BUILD, KEPT_BUILD, false)
            .unwrap();
    }
    let plan = Unit {
        build: Recipe::parse(
            "repo='demo'\nunit='builder'\n[[step]]\nname='compile'\nrun='true'",
            BUILD,
        )
        .unwrap(),
        tests: Recipe::parse(UNIT_TESTS, TESTS).unwrap(),
        test_rev: kept_rev(false),
        nightly: false,
        judged: false,
    };
    Plans(BTreeMap::from([("builder".into(), plan)]))
}
