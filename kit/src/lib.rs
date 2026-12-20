//! The v3 kit (design/v3/3-contracts.md, kit): connects a unit to the hub, its settings
//! and its health check, and serves the way out that every service has.
//!
//! It holds no message type but the envelope, the override and a message set aside.

pub mod adaptor;
pub mod clock;
pub mod command;
pub mod hub;
pub mod log;
pub mod service;
pub mod settings;
pub mod testing;
pub mod way;

pub use clock::{Clock, ScriptedClock, Time, UtcClock};
pub use hub::{
    About, Answer, Deliveries, Delivery, Doc, Draft, Envelope, EnvelopeSeat, Hub, HubError,
    Malformed, Message, NoteInbox, Place, Revision, Revisions, Seat, SeatKind, SendReceipt,
    key_token, read_key_token,
};
pub use service::{Ctx, Handled, Running, Service, Status, Unit};
pub use way::{
    Aside, Changed, Check, Claim, Item, Level, Override, Record, Reply, State, Taken, Up,
    WayOutcome,
};
