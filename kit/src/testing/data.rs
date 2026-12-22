//! Where the kit's own tests find what they read: `kit/` and `contracts/` of the checkout
//! that built them, or of the pack that they run from (`contract::root`). A pack is read
//! only where it holds each file as it was when the program was built (hgl-ai#2687).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[path = "data_list.rs"]
mod data_list;

const BUILT: &str = include_str!(concat!(env!("OUT_DIR"), "/test-data"));

/// The kit's directory.
#[allow(dead_code)] // Each test program uses some of these.
pub fn kit() -> PathBuf {
    root().join("kit")
}

/// The contracts of the tree.
#[allow(dead_code)]
pub fn contracts() -> PathBuf {
    root().join("contracts")
}

/// The contracts that the kit's sample units speak, with the common ones.
#[allow(dead_code)]
pub fn sample_contracts() -> Vec<PathBuf> {
    vec![
        contracts().join("common"),
        kit().join("tests/fixtures/contracts"),
    ]
}

fn root() -> PathBuf {
    static CHECKED: OnceLock<Vec<String>> = OnceLock::new();
    let root = hgl_ai_kit::testing::contract::root();
    // By where the program is, not by the path: a pack may be where the checkout was.
    if hgl_ai_kit::testing::contract::pack().is_some() {
        let wrong = CHECKED.get_or_init(|| differences(&root));
        assert!(
            wrong.is_empty(),
            "the pack's test data is not that of this build:\n  {}",
            wrong.join("\n  ")
        );
    }
    root
}

/// Each file of the pack at `root` that is missing, changed or not of this build.
pub fn differences(root: &Path) -> Vec<String> {
    let built: BTreeMap<&str, &str> = BUILT
        .lines()
        .filter_map(|l| l.split_once(' '))
        .map(|(hash, path)| (path, hash))
        .collect();
    let held = match data_list::list(root) {
        Ok(held) => held,
        Err(e) => return vec![format!("{}: {e}", root.display())],
    };
    let mut wrong: Vec<String> = built
        .iter()
        .filter_map(|(path, hash)| match held.get(*path) {
            None => Some(format!("missing: {path}")),
            Some(h) if h != hash => Some(format!("changed: {path}")),
            Some(_) => None,
        })
        .collect();
    let more = held.keys().filter(|p| !built.contains_key(p.as_str()));
    wrong.extend(more.map(|p| format!("not of this build: {p}")));
    if built.is_empty() {
        wrong.push("the build listed no test data".into());
    }
    wrong
}
