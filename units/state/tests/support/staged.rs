//! The kit's contract reader and hub layout take directories.
use super::inputs::CONTRACTS;
use hgl_ai_kit::testing::hub_process::OwnedDir;
use std::{fs, path::PathBuf};

pub struct Staged(OwnedDir);
impl Staged {
    /// Write each contract file that `keep` accepts, and the unit's manifest.
    pub fn new(keep: impl Fn(&str) -> bool) -> Self {
        let staged = Self(OwnedDir::new("state-contracts").unwrap());
        for (name, text) in CONTRACTS.iter().filter(|(name, _)| keep(name)) {
            let path = staged.contracts().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        fs::write(staged.unit(), include_str!("../../unit.toml")).unwrap();
        staged
    }
    pub fn contracts(&self) -> PathBuf {
        self.0.path().join("contracts")
    }
    pub fn unit(&self) -> PathBuf {
        self.0.path().join("unit.toml")
    }
}
