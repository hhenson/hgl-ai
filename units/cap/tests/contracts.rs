//! Validate the declared command and its fixtures independently of the OS.
use hgl_ai_kit::testing::player::{Contracts, UnitToml};
use std::path::Path;

#[test]
fn cap_contract() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let unit = UnitToml::load(&root.join("unit.toml")).unwrap();
    assert_eq!(unit.provides, ["cmd.cap.run.v1"]);
    assert_eq!(unit.commands, ["cap"]);
    assert!(unit.consumes.is_empty());
    let mut contracts = Contracts::open(&[root.join("../../contracts")]).unwrap();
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
