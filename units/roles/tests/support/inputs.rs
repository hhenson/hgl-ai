use hgl_ai_kit::testing::{contract_fixtures, hub_process::OwnedDir};

pub use hgl_ai_kit::testing::contract_fixtures::CONTRACTS;

/// Stage the contract files selected for a roles test.
pub fn staged(keep: impl Fn(&str) -> bool) -> OwnedDir {
    let dir = OwnedDir::new("roles-contracts").unwrap();
    contract_fixtures::stage(dir.path(), keep).unwrap();
    dir
}
