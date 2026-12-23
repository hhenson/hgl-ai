//! The contracts as the build read them (build.rs), each by its path under `contracts/`.
//! A tester has no checkout.
use hgl_ai_kit::testing::hub_process::OwnedDir;
use std::{collections::BTreeMap, fs, sync::LazyLock};

pub static CONTRACTS: LazyLock<BTreeMap<String, String>> = LazyLock::new(|| {
    serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/contracts.json"))).unwrap()
});

/// The kit's readers take a directory: each contract file that `keep` accepts, in one.
pub fn staged(keep: impl Fn(&str) -> bool) -> OwnedDir {
    let dir = OwnedDir::new("roles-contracts").unwrap();
    for (name, text) in CONTRACTS.iter().filter(|(name, _)| keep(name)) {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    dir
}
