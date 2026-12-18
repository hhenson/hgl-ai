//! The v3 kit (design/v3/3-contracts.md, kit): connects a unit to the hub, its settings
//! and its health check, and serves the way out that every service has.
//!
//! It holds no message type but the envelope, the override and a message set aside.

pub mod clock;
pub mod command;
pub mod hub;
pub mod log;
pub mod service;
pub mod settings;
pub mod testing;
pub mod way;

pub use clock::{Clock, ManualClock, SystemClock, Time};
pub use hub::{
    About, Answer, Deliveries, Delivery, Doc, Draft, Envelope, Hub, HubError, Malformed, Message,
    Place, Published, Revision, Revisions,
};
pub use service::{Ctx, Handled, Running, Service, Status, Unit};
pub use way::{Aside, Check, Override, Record, Reply, WayOutcome};
