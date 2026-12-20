use hgl_ai_kit::testing::player::{Contracts, UnitToml};
use std::path::{Path, PathBuf};

#[test]
fn installed_contracts() {
    let unit = UnitToml::load(Path::new("unit.toml")).unwrap();
    assert_eq!(unit.commands, ["install", "doctor"]);
    let mut contracts = Contracts::open(&[PathBuf::from("../../contracts")]).unwrap();
    let value = toml::from_str(include_str!("../unit.toml")).unwrap();
    assert!(contracts.check("file.unit.v1", &value).is_empty());
    for id in unit.consumes.iter().chain(&unit.provides) {
        let (good, bad) = contracts.examples(id).unwrap();
        assert!(!good.is_empty() && !bad.is_empty(), "{id}");
        for example in good {
            assert!(
                contracts.check(id, &example.value).is_empty(),
                "{:?}",
                example.file
            );
            let future = contracts.with_unknown(id, &example.value);
            assert!(
                contracts.check(id, &future).is_empty(),
                "{:?}",
                example.file
            );
        }
        for example in bad {
            assert!(
                !contracts.check(id, &example.value).is_empty(),
                "{:?}",
                example.file
            );
        }
    }
}
