//! What the contract player reads is embedded (build.rs): a tester has no checkout.
use std::path::PathBuf;

/// The unit's contracts and `unit.toml`, written to a private directory.
pub struct Inputs(tempfile::TempDir);

impl Inputs {
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let files: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/examples.rs"));
        assert!(!files.is_empty());
        for (name, bytes) in files {
            let path = dir.path().join("contracts").join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        }
        std::fs::write(
            dir.path().join("unit.toml"),
            include_bytes!("../../unit.toml"),
        )
        .unwrap();
        Self(dir)
    }
    pub fn contracts(&self) -> PathBuf {
        self.0.path().join("contracts")
    }
    pub fn unit_toml(&self) -> PathBuf {
        self.0.path().join("unit.toml")
    }
}
