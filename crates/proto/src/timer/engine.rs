//! Pure ticks-only scheduler state machine (design/components/scheduler.md, hgl-ai#1018).
//!
//! No I/O and no clock: the caller passes `now: Secs`.
//!
//! Crash/restart safety (PC-10):
//! 1. Before publishing a tick, the scheduler allocates [`PendingTick`] inside
//!    [`ScheduleState`] and commits `HGL_TIMERS/st.<name>` under its fenced lease.
//! 2. It publishes the [`Event`] on `HGL_EVENTS` with `Nats-Msg-Id = pending.id`.
//! 3. It clears `pending_tick` and commits `HGL_TIMERS/st.<name>`.
//!
//! A crash before (1) leaves `next` in the past so restart allocates and publishes it;
//! a crash between (1) and (2) recovers `pending_tick` and publishes it;
//! a crash between (2) and (3) republishes the exact same `id`, which JetStream
//! deduplicates, then clears `pending_tick`.

use serde::{Deserialize, Serialize};

use super::schedule::{Schedule, Secs};
use super::wire::{
    Created, Hb, ScheduleSource, ScheduleSpec, TRIGGER_MAX_AGE, TimerName, TriggerRequest,
    secs_to_stamp, tick_event_id,
};
use crate::{EVENT_VERSION, Event, EventKind, TickEvent, parse_stamp};

/// Upper bound on slots counted in a single catch-up step (reused from TIMER-12).
const SLOT_CAP: u32 = 100_000;

/// An allocated tick persisted in `HGL_TIMERS/st.<name>` before publishing to
/// `HGL_EVENTS`, so a crash/restart never loses or doubles a tick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingTick {
    pub id: String,
    pub seq: u64,
    pub due: Secs,
    pub fired_at: Secs,
    pub not_after: Secs,
    #[serde(default)]
    pub manual: bool,
}

impl PendingTick {
    /// Build the [`Event`] envelope published on `HGL_EVENTS` (`hgl.events.tick`).
    pub fn to_event(&self, schedule: &TimerName, publisher: &str) -> Event {
        Event {
            v: EVENT_VERSION,
            id: self.id.clone(),
            at: secs_to_stamp(self.fired_at),
            by: publisher.to_string(),
            kind: EventKind::Tick,
            repo: None,
            commit: None,
            pr: None,
            merge: None,
            forge: None,
            task: None,
            note: None,
            turn: None,
            ending: None,
            progress: None,
            retry: None,
            usage: None,
            refusal: None,
            tick: Some(TickEvent {
                schedule: schedule.as_str().to_string(),
                seq: self.seq,
                due: secs_to_stamp(self.due),
                not_after: secs_to_stamp(self.not_after),
                manual: self.manual,
            }),
        }
    }
}

/// Desired schedule definition fed into reconciliation (from config or dynamic `HGL_STATE`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesiredSchedule {
    pub name: TimerName,
    pub source: ScheduleSource,
    pub spec: ScheduleSpec,
    /// Optional Unix seconds when this schedule definition was created/updated (populated
    /// from `ScheduleDef.at` for dynamic schedules; `None` for config schedules, which
    /// use the reconciliation instant `now`).
    pub registered_at: Option<Secs>,
}

/// `HGL_TIMERS/st.<name>`: persisted state of one registered schedule, written solely by
/// the scheduler under its fenced lease, read by `schedule list`, the console and the watcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleState {
    pub name: TimerName,
    pub source: ScheduleSource,
    pub spec: ScheduleSpec,
    /// Human-readable one-line schedule description (e.g. `"every 5m"`).
    pub schedule_text: String,
    /// Per-registration monotonic generation (from `KV_HGL_TIMERS` stream sequence), mixed
    /// into [`tick_event_id`] so removing and recreating a schedule under the same name
    /// never reuses event ids within JetStream's duplicate window.
    #[serde(default)]
    pub generation: u64,
    /// Unix seconds when this schedule registration began; manual trigger requests written
    /// before this instant are ignored as stale.
    #[serde(default)]
    pub created_at: Secs,
    /// Unix seconds when the last tick was published (scheduled or manual).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_ran: Option<Secs>,
    /// Unix seconds of the last scheduled slot that produced a tick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_due: Option<Secs>,
    /// Unix seconds when the last manual trigger produced a tick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_manual: Option<Secs>,
    /// Unix seconds when the next scheduled tick is due (`None` once a one-shot ends).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<Secs>,
    /// Monotonic count of ticks allocated for this schedule.
    #[serde(default)]
    pub seq: u64,
    /// Total missed slots skipped (past grace, or earlier slots collapsed into one catch-up).
    #[serde(default)]
    pub misses: u64,
    /// Last manual trigger request id processed (idempotent across restarts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_trigger_id: Option<String>,
    /// Tick allocated and persisted, awaiting publish confirmation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_tick: Option<PendingTick>,
}

impl ScheduleState {
    /// True when the schedule has a due instant at or before `now`: a schedule that did
    /// not tick shows up here for the watcher.
    pub fn is_overdue(&self, now: Secs) -> bool {
        self.next.is_some_and(|n| n <= now)
    }

    /// True when the schedule is armed for a future instant.
    pub fn is_armed(&self, now: Secs) -> bool {
        self.next.is_some_and(|n| n > now)
    }
}

/// Outcome of evaluating a schedule at instant `now`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DueOutcome {
    /// Not due yet (or already has a `pending_tick` awaiting publish).
    Idle,
    /// One tick was allocated (and stored in `st.pending_tick`); `missed` earlier slots
    /// were skipped and added to `st.misses`.
    TickAllocated { tick: PendingTick, missed: u64 },
    /// One or more due slots were older than `grace`: no tick published, all `missed`
    /// slots added to `st.misses`, `st.next` advanced, `st.last_ran` unchanged.
    Skipped { missed: u64 },
}

/// Reconcile an existing stored state against a desired schedule definition at `now`.
/// `next_gen` is a strictly monotonic per-registration generation (e.g. the next
/// `KV_HGL_TIMERS` stream sequence) assigned when creating a new `ScheduleState` (or
/// upgrading a legacy state with `gen == 0`).
/// Returns `(state, changed)` where `changed` is true when `st.<name>` must be written.
pub fn reconcile_schedule(
    existing: Option<ScheduleState>,
    desired: &DesiredSchedule,
    next_gen: u64,
    now: Secs,
) -> (ScheduleState, bool) {
    let schedule_text = desired.spec.schedule.to_string();
    match existing {
        None => {
            let st = ScheduleState {
                name: desired.name.clone(),
                source: desired.source,
                spec: desired.spec.clone(),
                schedule_text,
                generation: next_gen.max(1),
                created_at: desired.registered_at.unwrap_or(now),
                last_ran: None,
                last_due: None,
                last_manual: None,
                next: desired.spec.schedule.first_next(now),
                seq: 0,
                misses: 0,
                last_trigger_id: None,
                pending_tick: None,
            };
            (st, true)
        }
        Some(mut st) => {
            let mut changed = false;
            if st.generation == 0 {
                st.generation = next_gen.max(1);
                changed = true;
            }
            if st.source != desired.source {
                st.source = desired.source;
                changed = true;
            }
            if st.spec != desired.spec {
                let schedule_changed = st.spec.schedule != desired.spec.schedule;
                st.spec = desired.spec.clone();
                st.schedule_text = schedule_text;
                if schedule_changed {
                    st.next = desired.spec.schedule.first_next(now);
                }
                changed = true;
            } else if st.schedule_text != schedule_text {
                st.schedule_text = schedule_text;
                changed = true;
            }
            (st, changed)
        }
    }
}

/// Evaluate whether `st` is due at `now` using the catch-up and grace rule:
/// - At most one catch-up tick (the newest missed slot) if `now - newest <= grace`.
/// - If `now - newest > grace`, all due slots are skipped and counted in `st.misses`,
///   and `st.last_ran` is NOT updated.
/// - Does nothing while `st.pending_tick` is still awaiting publication.
pub fn step_due(st: &mut ScheduleState, created: Created, now: Secs) -> DueOutcome {
    if st.pending_tick.is_some() {
        return DueOutcome::Idle;
    }
    let Some(next) = st.next.filter(|&n| n <= now) else {
        return DueOutcome::Idle;
    };
    match &st.spec.schedule {
        Schedule::At { at } => {
            let due = *at;
            st.next = None;
            if now - due <= st.spec.grace {
                let tick = allocate_tick(st, created, due, now, false);
                DueOutcome::TickAllocated { tick, missed: 0 }
            } else {
                st.misses = st.misses.saturating_add(1);
                DueOutcome::Skipped { missed: 1 }
            }
        }
        Schedule::Every { .. } | Schedule::Cron(_) | Schedule::Window(_) => {
            let (count, newest) = st.spec.schedule.slots_due(next, now, SLOT_CAP);
            let count = u64::from(count.max(1));
            let newest = newest.unwrap_or(next);
            st.next = st.spec.schedule.slot_after(now);
            if now - newest <= st.spec.grace {
                let missed = count - 1;
                st.misses = st.misses.saturating_add(missed);
                let tick = allocate_tick(st, created, newest, now, false);
                DueOutcome::TickAllocated { tick, missed }
            } else {
                st.misses = st.misses.saturating_add(count);
                DueOutcome::Skipped { missed: count }
            }
        }
        Schedule::After { .. } => {
            // Disallowed by ScheduleSpec::check; never fires if present in stale state.
            st.next = None;
            DueOutcome::Idle
        }
    }
}

/// Process a manual trigger request for `st` at `now`.
///
/// Guards against stale and duplicate requests:
/// - Idempotent by `req.id`: if `st.last_trigger_id == Some(req.id)` or a tick is already
///   pending, returns `None`.
/// - Rejects stale requests whose `req.at` is unparseable, older than [`TRIGGER_MAX_AGE`]
///   at `now`, or earlier than `st.created_at` (e.g. a lingering key left behind when a
///   schedule was removed and later recreated under the same name).
/// - Single-slot overwrite semantics: `HGL_STATE/schedule.trigger.<name>` holds only the
///   newest request, so concurrent triggers between scheduler steps coalesce into one tick.
/// - A manual trigger does NOT shift `st.next`.
pub fn step_manual_trigger(
    st: &mut ScheduleState,
    req: &TriggerRequest,
    created: Created,
    now: Secs,
) -> Option<PendingTick> {
    if st.pending_tick.is_some() {
        return None;
    }
    if st.last_trigger_id.as_deref() == Some(req.id.as_str()) {
        return None;
    }
    let req_at = parse_stamp(&req.at)?.timestamp();
    if now.saturating_sub(req_at) > TRIGGER_MAX_AGE {
        return None;
    }
    if st.created_at > 0 && req_at < st.created_at {
        return None;
    }
    st.last_trigger_id = Some(req.id.clone());
    Some(allocate_tick(st, created, now, now, true))
}

fn allocate_tick(
    st: &mut ScheduleState,
    created: Created,
    due: Secs,
    fired_at: Secs,
    manual: bool,
) -> PendingTick {
    st.seq = st.seq.saturating_add(1);
    st.last_ran = Some(fired_at);
    if manual {
        st.last_manual = Some(fired_at);
    } else {
        st.last_due = Some(due);
    }
    let tick = PendingTick {
        id: tick_event_id(&st.name, created, st.generation, st.seq),
        seq: st.seq,
        due,
        fired_at,
        not_after: fired_at.saturating_add(st.spec.not_after),
        manual,
    };
    st.pending_tick = Some(tick.clone());
    tick
}

/// Earliest `next` instant across all schedules.
pub fn next_wakeup<'a>(states: impl IntoIterator<Item = &'a ScheduleState>) -> Option<Secs> {
    states.into_iter().filter_map(|s| s.next).min()
}

/// Build the scheduler heartbeat summary from current schedules at `now`.
pub fn build_hb(
    instance: &str,
    lease: u64,
    created: Created,
    now: Secs,
    states: &[ScheduleState],
) -> Hb {
    let armed = states.iter().filter(|s| s.is_armed(now)).count() as u64;
    let overdue = states.iter().filter(|s| s.is_overdue(now)).count() as u64;
    Hb {
        instance: instance.to_string(),
        lease,
        at: now,
        created,
        schedules: states.len() as u64,
        armed,
        overdue,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timer::schedule::Cron;

    const CREATED: Created = 1_700_000_000_000_000_000;

    fn every_desired(name: &str, period: Secs, grace: Secs, not_after: Secs) -> DesiredSchedule {
        DesiredSchedule {
            name: TimerName::new(name).unwrap(),
            source: ScheduleSource::Config,
            spec: ScheduleSpec {
                schedule: Schedule::Every { period, offset: 0 },
                not_after,
                grace,
            },
            registered_at: None,
        }
    }

    #[test]
    fn due_gives_one_tick_and_advances_last_and_next() {
        let d = every_desired("watch", 300, 120, 60);
        // Registered at t=100 -> next is 300.
        let (mut st, changed) = reconcile_schedule(None, &d, 1, 100);
        assert!(changed);
        assert_eq!(st.next, Some(300));
        assert_eq!(st.last_ran, None);

        // Before due (t=299): idle.
        assert_eq!(step_due(&mut st, CREATED, 299), DueOutcome::Idle);
        assert_eq!(st.seq, 0);

        // At due (t=300): allocates exactly one tick.
        let DueOutcome::TickAllocated { tick, missed } = step_due(&mut st, CREATED, 300) else {
            panic!("expected tick");
        };
        assert_eq!(missed, 0);
        assert_eq!(tick.seq, 1);
        assert_eq!(tick.due, 300);
        assert_eq!(tick.fired_at, 300);
        assert_eq!(tick.not_after, 360);
        assert!(!tick.manual);
        assert_eq!(st.last_ran, Some(300));
        assert_eq!(st.last_due, Some(300));
        assert_eq!(st.next, Some(600));
        assert_eq!(st.pending_tick, Some(tick.clone()));

        // While pending_tick is set, another step at t=300 or t=600 does nothing.
        assert_eq!(step_due(&mut st, CREATED, 300), DueOutcome::Idle);
        assert_eq!(step_due(&mut st, CREATED, 600), DueOutcome::Idle);

        // Event envelope validates cleanly.
        let ev = tick.to_event(&st.name, "scheduler");
        ev.check().unwrap();
        assert_eq!(ev.kind, EventKind::Tick);
        let payload = ev.tick.unwrap();
        assert_eq!(payload.schedule, "watch");
        assert_eq!(payload.seq, 1);
        assert!(!payload.manual);

        // Clear pending_tick after publish; second call at t=300 is still idle.
        st.pending_tick = None;
        assert_eq!(step_due(&mut st, CREATED, 300), DueOutcome::Idle);
    }

    #[test]
    fn catch_up_emits_at_most_one_tick_within_grace_and_counts_earlier_misses() {
        let d = every_desired("digest", 300, 120, 60);
        let (mut st, _) = reconcile_schedule(None, &d, 1, 100);
        assert_eq!(st.next, Some(300));

        // Outage from t=100 to t=960: slots 300, 600, 900 were due.
        // Newest slot is 900; now - newest = 60 <= grace (120) -> 1 catch-up tick, 2 misses.
        let DueOutcome::TickAllocated { tick, missed } = step_due(&mut st, CREATED, 960) else {
            panic!("expected one catch-up tick");
        };
        assert_eq!(missed, 2);
        assert_eq!(st.misses, 2);
        assert_eq!(tick.due, 900);
        assert_eq!(tick.fired_at, 960);
        assert_eq!(tick.not_after, 1020);
        assert_eq!(st.last_ran, Some(960));
        assert_eq!(st.last_due, Some(900));
        assert_eq!(st.next, Some(1200));
    }

    #[test]
    fn missed_by_more_than_grace_is_skipped_counted_and_leaves_last_ran_unchanged() {
        let d = every_desired("report", 300, 60, 60);
        let (mut st, _) = reconcile_schedule(None, &d, 1, 100);

        // First tick succeeds at t=300.
        assert!(matches!(
            step_due(&mut st, CREATED, 300),
            DueOutcome::TickAllocated { .. }
        ));
        st.pending_tick = None;
        assert_eq!(st.last_ran, Some(300));
        assert_eq!(st.next, Some(600));

        // Outage until t=1000: slots 600 and 900 are both past grace (1000 - 900 = 100 > 60).
        assert_eq!(
            step_due(&mut st, CREATED, 1000),
            DueOutcome::Skipped { missed: 2 }
        );
        assert_eq!(st.misses, 2);
        assert_eq!(st.seq, 1, "no tick allocated");
        assert_eq!(st.pending_tick, None);
        // last_ran stays at 300, next moves to 1200: watcher sees the gap and misses.
        assert_eq!(st.last_ran, Some(300));
        assert_eq!(st.next, Some(1200));
    }

    #[test]
    fn one_shot_fires_within_grace_or_skips_and_never_rearms() {
        let desired = DesiredSchedule {
            name: TimerName::new("once").unwrap(),
            source: ScheduleSource::Dynamic,
            spec: ScheduleSpec {
                schedule: Schedule::At { at: 500 },
                not_after: 60,
                grace: 30,
            },
            registered_at: Some(100),
        };
        // Within grace (525 - 500 = 25 <= 30) -> fires once, next becomes None.
        let (mut st, _) = reconcile_schedule(None, &desired, 1, 100);
        assert_eq!(st.next, Some(500));
        let DueOutcome::TickAllocated { tick, missed } = step_due(&mut st, CREATED, 525) else {
            panic!("expected one-shot tick");
        };
        assert_eq!(missed, 0);
        assert_eq!(tick.due, 500);
        assert_eq!(st.next, None);
        st.pending_tick = None;
        assert_eq!(step_due(&mut st, CREATED, 600), DueOutcome::Idle);

        // Past grace (531 - 500 = 31 > 30) -> skipped, counted, next becomes None.
        let (mut st2, _) = reconcile_schedule(None, &desired, 2, 100);
        assert_eq!(
            step_due(&mut st2, CREATED, 531),
            DueOutcome::Skipped { missed: 1 }
        );
        assert_eq!(st2.misses, 1);
        assert_eq!(st2.last_ran, None);
        assert_eq!(st2.next, None);
    }

    #[test]
    fn manual_trigger_emits_manual_tick_preserves_next_and_is_idempotent() {
        let d = every_desired("watch", 300, 60, 60);
        let (mut st, _) = reconcile_schedule(None, &d, 1, 100);
        assert_eq!(st.next, Some(300));

        let req = TriggerRequest {
            id: "trig-1".into(),
            by: "owner".into(),
            at: secs_to_stamp(150),
        };
        let tick = step_manual_trigger(&mut st, &req, CREATED, 150).expect("manual tick");
        assert!(tick.manual);
        assert_eq!(tick.seq, 1);
        assert_eq!(tick.due, 150);
        assert_eq!(tick.fired_at, 150);
        assert_eq!(tick.not_after, 210);
        assert_eq!(st.next, Some(300), "manual trigger must not shift next");
        assert_eq!(st.last_ran, Some(150));
        assert_eq!(st.last_manual, Some(150));

        let ev = tick.to_event(&st.name, "scheduler");
        ev.check().unwrap();
        assert!(ev.tick.unwrap().manual);

        // Clear pending and replay same request id (e.g. after restart): no second tick.
        st.pending_tick = None;
        assert_eq!(step_manual_trigger(&mut st, &req, CREATED, 155), None);

        // A new request id fires again.
        let req2 = TriggerRequest {
            id: "trig-2".into(),
            by: "controller".into(),
            at: secs_to_stamp(160),
        };
        let tick2 = step_manual_trigger(&mut st, &req2, CREATED, 160).expect("second manual tick");
        assert!(tick2.manual);
        assert_eq!(tick2.seq, 2);
        assert_eq!(st.next, Some(300));
    }

    #[test]
    fn stale_manual_triggers_by_age_or_prior_registration_are_ignored() {
        let d = every_desired("watch", 300, 60, 60);
        // Recreated at t=500 with gen=2.
        let (mut st, _) = reconcile_schedule(None, &d, 2, 500);
        assert_eq!(st.created_at, 500);
        assert_eq!(st.generation, 2);

        // Trigger predating recreation (even though within TRIGGER_MAX_AGE): ignored.
        let pre_recreate = TriggerRequest {
            id: "trig-before".into(),
            by: "owner".into(),
            at: secs_to_stamp(450),
        };
        assert_eq!(
            step_manual_trigger(&mut st, &pre_recreate, CREATED, 510),
            None
        );
        assert_eq!(st.seq, 0);

        // Day-old trigger (past TRIGGER_MAX_AGE): ignored even if after created_at.
        let day_old = TriggerRequest {
            id: "trig-day-old".into(),
            by: "owner".into(),
            at: secs_to_stamp(505),
        };
        assert_eq!(
            step_manual_trigger(&mut st, &day_old, CREATED, 505 + TRIGGER_MAX_AGE + 1),
            None
        );
        assert_eq!(st.seq, 0);

        // Fresh trigger at boundary (now - at == TRIGGER_MAX_AGE) is accepted.
        let fresh = TriggerRequest {
            id: "trig-fresh".into(),
            by: "owner".into(),
            at: secs_to_stamp(505),
        };
        let tick = step_manual_trigger(&mut st, &fresh, CREATED, 505 + TRIGGER_MAX_AGE)
            .expect("fresh trigger at boundary accepted");
        assert!(tick.manual);
        assert_eq!(tick.seq, 1);
    }

    #[test]
    fn overdue_schedule_shows_in_last_and_next_and_heartbeat_for_watcher() {
        let d = every_desired("watch", 300, 60, 60);
        let (st, _) = reconcile_schedule(None, &d, 1, 100);
        assert!(st.is_armed(200));
        assert!(!st.is_overdue(200));
        // If the scheduler has not ticked by t=305, next (300) <= now (305).
        assert!(st.is_overdue(305));
        assert!(!st.is_armed(305));
        assert_eq!(st.last_ran, None);
        assert_eq!(st.next, Some(300));

        let hb = build_hb("hub-1:7", 1, CREATED, 305, std::slice::from_ref(&st));
        assert_eq!(hb.schedules, 1);
        assert_eq!(hb.armed, 0);
        assert_eq!(hb.overdue, 1);

        // Reconciling an unchanged schedule preserves state across restarts.
        let (reconciled, changed) = reconcile_schedule(Some(st.clone()), &d, 99, 305);
        assert!(!changed);
        assert_eq!(reconciled, st);
    }

    #[test]
    fn cron_schedule_ticks_at_calendar_slot() {
        let cron = Cron::new("0 * * * *", "UTC").unwrap();
        let desired = DesiredSchedule {
            name: TimerName::new("hourly-digest").unwrap(),
            source: ScheduleSource::Config,
            spec: ScheduleSpec {
                schedule: Schedule::Cron(cron),
                not_after: 300,
                grace: 300,
            },
            registered_at: None,
        };
        // t = 2026-12-06T14:30:00Z = 1796567400
        let t0 = crate::parse_stamp("20261206T143000Z").unwrap().timestamp();
        let t_hour = crate::parse_stamp("20261206T150000Z").unwrap().timestamp();
        let t_next = crate::parse_stamp("20261206T160000Z").unwrap().timestamp();
        let (mut st, _) = reconcile_schedule(None, &desired, 1, t0);
        assert_eq!(st.next, Some(t_hour));
        let DueOutcome::TickAllocated { tick, missed } = step_due(&mut st, CREATED, t_hour) else {
            panic!("expected cron tick");
        };
        assert_eq!(missed, 0);
        assert_eq!(tick.due, t_hour);
        assert_eq!(st.next, Some(t_next));
    }
}
