//! The v3 kit (design/v3/3-contracts.md, kit): connects a unit to the hub, its settings
//! and its health check, and serves the way out that every service has.
//!
//! It holds no message type but the envelope, the override and a message set aside.

pub mod clock;
pub mod hub;
pub mod testing;

pub use clock::{Clock, ManualClock, SystemClock, Time};
pub use hub::{
    About, Answer, Deliveries, Delivery, Doc, Draft, Envelope, Hub, HubError, Malformed, Message,
    Place, Published, Revision, Revisions,
};
