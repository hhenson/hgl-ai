pub mod build_speed;
pub mod channel;
pub mod digest;
pub mod gate_speed;
pub mod item;
pub mod notify;
pub mod place;
pub mod program;
pub mod redact;
pub mod release;
pub mod report;
pub mod schema;
pub mod sender;
pub mod service;
pub mod settings;
pub mod stall;
pub mod wake;
pub mod way;

#[cfg(test)]
#[path = "../tests/support/hub.rs"]
pub(crate) mod test_hub;

include!("../../../ci/v3-unit.rs");
