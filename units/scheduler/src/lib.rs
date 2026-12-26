//! The v3 scheduler unit (#2393): says when each timed job is due, by a tick,
//! and does none of the work.

pub mod command;
pub mod engine;
pub mod rules;
pub mod runner;
pub mod schedule;
pub mod schema;
pub mod service;
pub mod store;
pub mod wire;

pub use engine::{
    DesiredSchedule, DueOutcome, PendingTick, ScheduleState, build_hb, next_wakeup,
    reconcile_schedule, step_due, step_manual_trigger,
};
pub use runner::{HubSchedulerBackend, SchedulerBackend, SchedulerEngine, StepSummary};
pub use schedule::{
    Cron, Level, Schedule, ScheduleError, Secs, Span, Window, next_after, next_every,
};
pub use service::{Driver, default_instance, start, start_with};
pub use store::{
    StoreError, TimerStore, read_rules_schedules, schedule_get, schedule_list, scheduler_hb,
};
pub use wire::{
    Created, DEFAULT_GRACE, DEFAULT_NOT_AFTER, HB_DOC, HB_EVERY, HB_STALE, Hb, LEASE_DOC,
    LEASE_REFRESH_EVERY, LEASE_TTL, MIN_PERIOD, RULES_DOC, STATE_DOC_PREFIX, ScheduleDef,
    ScheduleSource, ScheduleSpec, TICK_KIND, TRIGGER_DOC_PREFIX, TRIGGER_KIND, TRIGGER_MAX_AGE,
    TickEvent, TimerName, TriggerBody, TriggerRequest, WireError, normalize_instance,
    schedule_state_doc, schedule_trigger_doc, secs_to_stamp, tick_event_id,
};
