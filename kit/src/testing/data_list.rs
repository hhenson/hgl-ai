//! What the kit's tests read, as a list of files: `build.rs` makes it of the checkout and
//! `data.rs` of a pack, with one compiler, so one hash.

use std::collections::BTreeMap;
use std::hash::Hasher as _;
use std::path::Path;

/// Under the directory that holds `kit/` and `contracts/`.
pub const DATA: [&str; 3] = [
    "contracts",
    "kit/tests/fixtures",
    "kit/tests/sample_unit/unit.toml",
];

/// Each JSON and TOML file of [`DATA`] under `root`, by its path there, and its hash.
pub fn list(root: &Path) -> std::io::Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    let mut left: Vec<String> = DATA.iter().map(|d| (*d).to_owned()).collect();
    while let Some(path) = left.pop() {
        let at = root.join(&path);
        if at.is_dir() {
            for entry in std::fs::read_dir(&at)? {
                left.push(format!("{path}/{}", entry?.file_name().to_string_lossy()));
            }
        } else if at.exists() && (path.ends_with(".json") || path.ends_with(".toml")) {
            let mut hash = std::hash::DefaultHasher::new();
            hash.write(&std::fs::read(&at)?);
            files.insert(path, format!("{:016x}", hash.finish()));
        }
    }
    Ok(files)
}
