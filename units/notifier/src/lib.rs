pub mod build_speed;
pub mod channel;
pub mod digest;
pub mod gate_speed;
pub mod item;
pub mod notify;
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

include!("../../../ci/v3-unit.rs");
