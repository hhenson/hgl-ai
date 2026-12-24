//! The tree's contracts, with the builder and the tester at one identity or at one
//! for each host. The tests state which and hold for the tree's rows either way
//! (hgl-ai#2680).
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

/// A copy of `contracts` at `to`. The examples are links.
pub fn scoped(contracts: &Path, to: PathBuf, per_host: bool) -> PathBuf {
    copy(&fs::canonicalize(contracts).unwrap(), &to);
    for unit in ["builder", "tester"] {
        let file = to.join(unit).join("hub.toml");
        let own = format!("identity = \"{unit}\"\n");
        let text = fs::read_to_string(&file)
            .unwrap()
            .replace("per_host = true\n", "")
            .replace("per_host = false\n", "");
        assert!(text.contains(&own));
        let stated = format!("{own}per_host = {per_host}\n");
        fs::write(&file, text.replace(&own, &stated)).unwrap();
    }
    to
}

/// Copy `from` to `to`. The examples are links.
pub fn copy(from: &Path, to: &Path) {
    fs::create_dir(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let path = entry.unwrap().path();
        let target = to.join(path.file_name().unwrap());
        if path.extension().is_some_and(|x| x == "examples") {
            symlink(path, target).unwrap();
        } else if path.is_dir() {
            copy(&path, &target);
        } else {
            fs::copy(path, target).unwrap();
        }
    }
}
