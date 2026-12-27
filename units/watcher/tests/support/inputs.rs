//! The contracts as the build read them (build.rs), each by its path under `contracts/`.
//! A tester has no checkout.
use std::{collections::BTreeMap, sync::LazyLock};

pub static CONTRACTS: LazyLock<BTreeMap<String, String>> = LazyLock::new(|| {
    serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/contracts.json"))).unwrap()
});
