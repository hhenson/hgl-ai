//! The scheduler's pure parts (design/components/scheduler.md, hgl-ai#1018): schedule
//! arithmetic, wire records, and the ticks-only state machine with catch-up, grace,
//! restart recovery and manual triggers. No I/O; time is passed in.

pub mod catalog;
pub mod engine;
pub mod schedule;
pub mod wire;

pub use catalog::{
    S4_SCHEDULES, SCHEDULE_BRIDGE_CLEAN, SCHEDULE_BRIDGE_RECLAIM, SCHEDULE_BRIDGE_REPORT,
    SCHEDULE_BUILDER_PROBE, SCHEDULE_BUILDER_SWEEP, SCHEDULE_FLEET_HEALTH, SCHEDULE_FORGE_BACKUP,
    SCHEDULE_FORGE_DOCTOR, SCHEDULE_GATE_SPEED, SCHEDULE_NIGHTLY, SCHEDULE_PRECHECK_HARVEST,
    SCHEDULE_RELEASE_BACK, SCHEDULE_USAGE_POLL, is_s4_schedule, s4_schedule_names,
};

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
