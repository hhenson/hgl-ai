//! The scheduler's pure parts (design/components/scheduler.md, hgl-ai#1018): schedule
//! arithmetic, wire records, and the ticks-only state machine with catch-up, grace,
//! restart recovery and manual triggers. No I/O; time is passed in.

pub mod engine;
pub mod schedule;
pub mod wire;

pub use engine::{
    DesiredSchedule, DueOutcome, PendingTick, ScheduleState, build_hb, next_wakeup,
    reconcile_schedule, step_due, step_manual_trigger,
};
pub use schedule::{Cron, Level, Schedule, ScheduleError, Secs, Span, Window, train_timer_name};
pub use wire::{
    Created, DEFAULT_GRACE, DEFAULT_NOT_AFTER, HB_EVERY, HB_KEY, HB_STALE, Hb, MIN_PERIOD,
    STATE_PREFIX, ScheduleDef, ScheduleSource, ScheduleSpec, TRIGGER_MAX_AGE, TimerName,
    TriggerRequest, schedule_def_key, schedule_state_key, schedule_trigger_key, secs_to_stamp,
    tick_event_id,
};
