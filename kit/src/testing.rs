//! The test harness: the hub suite, the schema check, the players, the contract tests
//! and the waits that fail where they can never end.

pub mod admission;
pub mod artifact;
pub mod command_player;
pub mod contract;
pub mod contract_fixtures;
#[cfg(test)]
pub(crate) mod data;
#[cfg(unix)]
pub mod forgotten_mark;
pub mod hub_process;
pub mod hub_suite;
pub mod layout;
pub mod player;
pub mod relay;
pub mod waits;
/// The schema check, which running code has as [`crate::contract::schema`].
pub use crate::contract::schema;
