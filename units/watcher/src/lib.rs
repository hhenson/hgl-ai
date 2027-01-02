//! The v3 watcher unit (`units/watcher/`): looks for what is stuck and publishes
//! `evt.watcher.stall`. Public is what the program and the tests outside the crate call, so
//! that the compiler reports the rest where it has no caller.

mod buckets;
mod checks;
pub mod command;
mod disk;
mod fleet_health;
mod heartbeat;
mod hub_store;
pub mod ledger;
mod readers;
mod rules;
pub mod schema;
pub mod service;
mod stall;
mod test_queue;
#[cfg(test)]
mod tests;
mod turns;
mod waits;
pub mod way;

pub use hub_store::{Absent, Monitor, Port};
pub use readers::Placements;
