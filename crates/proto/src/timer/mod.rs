//! The hub timer service's pure parts (docs/design.md §10, hgl-ai#742): schedule
//! arithmetic and the fire's state machine. No I/O; time is passed in.

pub mod fire;
pub mod schedule;

pub use schedule::{Cron, Level, Schedule, ScheduleError, Secs, Span, Window, train_timer_name};

#[cfg(test)]
mod sim;
