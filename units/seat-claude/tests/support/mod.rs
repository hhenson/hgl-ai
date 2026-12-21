//! What the tests read, embedded in the test program: a tester runs it from an
//! extracted pack, with no checkout.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

/// The built program: `bin/seat-claude` beside the pack's `tests/`, else Cargo's. A pack
/// without it fails; it never falls back to the build that made it.
pub fn binary() -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap();
    if dir.ends_with("tests") {
        return dir.parent().unwrap().join("bin/seat-claude");
    }
    env!("CARGO_BIN_EXE_seat-claude").into()
}

/// The stand-in, its fixtures, the manifest and the contracts, laid out as in the unit.
pub struct Data(tempfile::TempDir);

static SHARED: Mutex<Weak<Data>> = Mutex::new(Weak::new());

impl Data {
    /// The one copy that all live hosts share. A test starts programs only while it holds
    /// a host, so none is forked while the stand-in is open for writing: Linux refuses to
    /// run a file that a forked child still holds so (ETXTBSY).
    pub fn shared() -> Arc<Data> {
        let mut shared = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(data) = shared.upgrade() {
            return data;
        }
        let data = Arc::new(Data::unpack());
        *shared = Arc::downgrade(&data);
        data
    }

    fn unpack() -> Data {
        let data = Data(tempfile::tempdir().unwrap());
        let contracts: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/examples.rs"));
        for (name, bytes) in contracts {
            write(&data.path("contracts").join(name), bytes);
        }
        let files: [(&str, &[u8]); 4] = [
            ("unit.toml", include_bytes!("../../unit.toml")),
            (
                "fixtures/claude-auth.json",
                include_bytes!("../../fixtures/claude-auth.json"),
            ),
            (
                "fixtures/claude-usage.txt",
                include_bytes!("../../fixtures/claude-usage.txt"),
            ),
            (
                "tests/stand-in/claude",
                include_bytes!("../stand-in/claude"),
            ),
        ];
        for (name, bytes) in files {
            write(&data.path(name), bytes);
        }
        std::fs::set_permissions(data.stand_in(), std::fs::Permissions::from_mode(0o700)).unwrap();
        data
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    pub fn stand_in(&self) -> PathBuf {
        self.path("tests/stand-in/claude")
    }

    pub fn unit_toml(&self) -> PathBuf {
        self.path("unit.toml")
    }

    pub fn contracts(&self) -> [PathBuf; 3] {
        ["common", "seat", "bridge"].map(|owner| self.path("contracts").join(owner))
    }
}

fn write(path: &Path, bytes: &[u8]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}
