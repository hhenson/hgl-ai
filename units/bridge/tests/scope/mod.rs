//! The tree's contracts, with the builder and the tester at one identity or at one
//! for each host. The tests state which and hold for the tree's rows either way
//! (hgl-ai#2680).
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError, Weak},
};

/// A copy of the contracts that the tests running at one time share. They only read it.
/// The last of them removes it.
pub struct Shared(tempfile::TempDir);

impl Shared {
    pub fn path(&self) -> PathBuf {
        self.0.path().join("contracts")
    }
}

/// [`scoped`], once for the tests that run at one time. A test that starts afresh again and
/// again holds one of its own from before the first time, so that the copy stays.
pub fn shared(contracts: &Path, per_host: bool) -> Arc<Shared> {
    static COPIES: [Mutex<Weak<Shared>>; 2] = [const { Mutex::new(Weak::new()) }; 2];
    let mut copy = COPIES[usize::from(per_host)]
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    copy.upgrade().unwrap_or_else(|| {
        let made = Arc::new(Shared(tempfile::tempdir().unwrap()));
        scoped(contracts, made.path(), per_host);
        *copy = Arc::downgrade(&made);
        made
    })
}

/// A copy of `contracts` at `to`. The examples are links.
fn scoped(contracts: &Path, to: PathBuf, per_host: bool) {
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
