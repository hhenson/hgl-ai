//! Validate the declared command and its fixtures independently of the OS.
use hgl_ai_kit::testing::player::{Contracts, UnitToml};

mod inputs;

#[test]
fn cap_contract() {
    let inputs = inputs::Inputs::new();
    let unit = UnitToml::load(&inputs.unit_toml()).unwrap();
    assert_eq!(unit.provides, ["cmd.cap.run.v1"]);
    assert_eq!(unit.commands, ["cap"]);
    assert!(unit.consumes.is_empty());
    let mut contracts = Contracts::open(&[inputs.contracts()]).unwrap();
    for id in unit.provides {
        let (ok, bad) = contracts.examples(&id).unwrap();
        assert!(!ok.is_empty() && !bad.is_empty());
        for example in ok {
            let errors = contracts.check(&id, &example.value);
            assert!(errors.is_empty(), "{:?}: {errors:?}", example.file);
        }
        for example in bad {
            assert!(
                !contracts.check(&id, &example.value).is_empty(),
                "{:?}",
                example.file
            );
        }
    }
}

#[test]
fn release_tests_run_each_program_after_its_tier() {
    // Cargo's target names, which the pack keeps. Stable libtest takes no --format=json.
    // The two library filters select every case once. The harness of the `hgl-ai`
    // program has no case. No step is left out of a platform.
    let expected = [
        r#"name = "unit""#,
        r#"run = "tests/hgl_ai_cap --skip integration::""#,
        r#"name = "contracts""#,
        r#"run = "tests/contracts""#,
        r#"needs = ["step:unit"]"#,
        r#"name = "integration-library""#,
        r#"run = "tests/hgl_ai_cap integration::""#,
        r#"needs = ["step:contracts"]"#,
        r#"name = "cap""#,
        r#"run = "tests/cap""#,
        r#"needs = ["step:contracts"]"#,
        r#"name = "integration""#,
        r#"run = "tests/integration""#,
        r#"needs = ["step:contracts"]"#,
    ];
    // The unit has no TOML parser; the file keeps one `key = value` per line.
    let found: Vec<_> = include_str!("../tests.toml")
        .lines()
        .filter(|l| {
            ["name ", "run ", "needs ", "platforms "]
                .iter()
                .any(|k| l.starts_with(k))
        })
        .collect();
    assert_eq!(found, expected);
    assert_eq!(include_str!("../tests.toml").matches("[[step]]").count(), 5);
}
