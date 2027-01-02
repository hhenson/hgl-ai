//! Published schemas, manifests and examples for test binaries that run without a checkout.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use super::hub_process::OwnedDir;

static FILES: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/contract-fixtures.rs"));

/// The text of each fixture, keyed by its slash-separated path under `contracts/`.
pub static CONTRACTS: LazyLock<BTreeMap<String, String>> = LazyLock::new(|| {
    FILES
        .iter()
        .map(|&(name, text)| (name.into(), text.into()))
        .collect()
});

/// Stage the selected fixtures below `root`. Return the staged contract roots in path order.
pub fn stage(root: &Path, keep: impl Fn(&str) -> bool) -> io::Result<Vec<PathBuf>> {
    let mut roots = BTreeSet::new();
    for &(name, text) in FILES.iter().filter(|(name, _)| keep(name)) {
        let path = root.join(name);
        fs::create_dir_all(path.parent().expect("fixture has a parent"))?;
        fs::write(path, text)?;
        if let Some((unit, _)) = name.split_once('/') {
            roots.insert(root.join(unit));
        }
    }
    Ok(roots.into_iter().collect())
}

/// Stage the selected contracts and a unit manifest in a directory owned by the caller.
pub fn stage_unit(
    prefix: &str,
    manifest: &str,
    keep: impl Fn(&str) -> bool,
) -> io::Result<(OwnedDir, Vec<PathBuf>, PathBuf)> {
    let dir = OwnedDir::new(prefix)?;
    let roots = stage(&dir.path().join("contracts"), keep)?;
    let unit = dir.path().join("unit.toml");
    fs::write(&unit, manifest)?;
    Ok((dir, roots, unit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::player::{Contracts, UnitToml};

    #[test]
    fn packed_fixtures_stage_only_selected_contracts() {
        let schema = "rules/doc.rules.v2.schema.json";
        let example = "rules/doc.rules.v2.examples/ok/empty.json";
        let manifest = "name = \"rules\"\nprovides = [\"doc.rules.v2\"]\n";
        let (dir, roots, unit) = stage_unit("kit-contract-fixtures", manifest, |name| {
            matches!(name, "rules/hub.toml") || name == schema || name == example
        })
        .unwrap();

        let root = dir.path().join("contracts");
        assert_eq!(roots, [root.join("rules")]);
        assert_eq!(fs::read_to_string(&unit).unwrap(), manifest);
        let unit = UnitToml::load(&unit).unwrap();
        assert_eq!(unit.name, "rules");
        let contracts = Contracts::open(&roots).unwrap();
        let (ok, bad) = contracts.examples(&unit.provides[0]).unwrap();
        assert_eq!(ok.len(), 1);
        assert!(bad.is_empty());
        assert_eq!(ok[0].file, root.join(example));
        assert_eq!(
            ok[0].value,
            serde_json::from_str::<serde_json::Value>(&CONTRACTS[example]).unwrap()
        );
        for name in [schema, example, "rules/hub.toml"] {
            assert_eq!(
                fs::read_to_string(root.join(name)).unwrap(),
                CONTRACTS[name]
            );
        }
        assert!(!root.join("common").exists());
    }
}
