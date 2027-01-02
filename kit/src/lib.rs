//! The v3 kit (design/v3/3-contracts.md, kit): connects a unit to the hub, its settings
//! and its health check, and serves the way out that every service has.
//!
//! It holds no message type but the envelope, the override and a message set aside.

// `testing/data.rs` is of this crate's tests and of the test programs.
#[cfg(test)]
extern crate self as hgl_ai_kit;

#[cfg(target_os = "macos")]
pub mod acl;
pub mod adaptor;
pub mod admission;
#[cfg(unix)]
pub mod apple;
pub mod cap;
pub mod clock;
pub mod command;
pub mod command_path;
pub mod compile_command;
pub mod contract;
pub mod contract_check;
#[cfg(any(windows, test))]
mod drain;
pub mod failure_log;
#[cfg(unix)]
pub mod files;
pub mod fleet;
mod glob;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod host_memory;
pub mod hub;
pub mod journal;
pub mod kept_gate;
pub mod landing;
pub mod lease;
pub mod live;
pub mod log;
pub mod login_file;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod nofile;
pub mod peaks;
pub mod powershell;
pub mod rank;
pub mod ready;
pub mod redact;
pub mod replaced;
#[cfg(any(feature = "schedule", test))]
pub mod schedule;
pub mod service;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod session;
pub mod settings;
#[cfg(target_os = "linux")]
pub mod slice_record;
pub mod standby;
pub mod sys;
pub mod testing;
pub mod tiers;
pub mod tuning;
pub mod wait;
pub mod way;
#[cfg(windows)]
pub mod windows;

pub use clock::{Clock, ScriptedClock, Time, UtcClock};
pub use contract::{Contract, Open, Refused};
pub use glob::glob;
pub use hub::HeldKeys;
pub use hub::{
    About, Answer, Deliveries, Delivery, Doc, DocRow, DocRows, Draft, Envelope, EnvelopeSeat,
    EventStep, EventsFence, Held, HeldDocs, Hub, HubError, KeyPart, Malformed, Message, NoteInbox,
    Place, ReaderState, Revision, Revisions, Seat, SeatKind, SendReceipt, StartBack, StreamState,
    UnreadDoc, key_token, read_key_token,
};
pub use journal::{Cause, Effect, Lane, Sent};
pub use lease::{
    Lease, LeaseError, LockRecord, fenced_write, lock_acquire, lock_get, lock_take_over,
};
pub use live::{Live, Settings};
pub use service::{Cost, Ctx, Handled, Running, Service, Status, Unit, Worked};
pub use way::{
    Alive, Aside, Changed, Check, Claim, Item, Level, Override, Record, Reply, Sign, State, Taken,
    Up, WayOutcome,
};
