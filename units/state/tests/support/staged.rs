//! The kit's contract reader and hub layout take directories.
use hgl_ai_kit::testing::contract_fixtures;
use hgl_ai_kit::testing::hub_process::OwnedDir;
use std::path::PathBuf;

pub struct Staged(OwnedDir);
impl Staged {
    /// Write each contract file that `keep` accepts, and the unit's manifest.
    pub fn new(keep: impl Fn(&str) -> bool) -> Self {
        let (dir, _, _) =
            contract_fixtures::stage_unit("state-contracts", include_str!("../../unit.toml"), keep)
                .unwrap();
        Self(dir)
    }
    pub fn contracts(&self) -> PathBuf {
        self.0.path().join("contracts")
    }
    pub fn unit(&self) -> PathBuf {
        self.0.path().join("unit.toml")
    }
}
