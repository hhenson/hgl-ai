//! The v3 notifier unit (hgl-ai#2400): what is urgent, and each release
//! that is out, goes to the owner at once; the rest arrives in the scheduled digest.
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
