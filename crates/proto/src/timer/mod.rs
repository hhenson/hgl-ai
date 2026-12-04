//! The hub timer service's pure parts (docs/design.md §10, hgl-ai#742): schedule
//! arithmetic, the fire's state machine, and the wire records, names, limits and
//! signing domains. No I/O; time is passed in.

pub mod fire;
pub mod schedule;
pub mod wire;

pub use schedule::{Cron, Level, Schedule, ScheduleError, Secs, Span, Window, train_timer_name};
pub use wire::{
    Act, BODY_MAX, DATA_MAX, FIRE_DOMAIN, HB_EVERY, Hb, MIN_SEAT_PERIOD, MIN_SERVICE_PERIOD,
    NOTE_DOMAIN, NoteDomain, REQUEST_DOMAIN, SEAT_TIMER_LIMIT, TimerName, fire_sign, fire_verify,
    note_sign, note_verify, request_expired, request_sign, request_verify, timer_id,
};

#[cfg(test)]
mod sim;
