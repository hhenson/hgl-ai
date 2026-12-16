//! Canonical schedule names for the active S4 timed jobs
//! (`design/components/scheduler.md`, hgl-ai#1396).
//!
//! No host, repository, or provider deployment literals live here (`hgl-ai#839`).

use super::wire::TimerName;

/// Daily pre-check harvest (`crates/gh`, S4b #1397).
pub const SCHEDULE_PRECHECK_HARVEST: &str = "precheck-harvest";
/// Builder periodic verdict sweep (`crates/build`, S4b #1397).
pub const SCHEDULE_BUILDER_SWEEP: &str = "builder-sweep";
/// Builder periodic toolchain probe (`crates/build`, S4b #1397).
pub const SCHEDULE_BUILDER_PROBE: &str = "builder-probe";
/// Forge and hub off-host backup (`crates/install`, S4c #1398).
pub const SCHEDULE_FORGE_BACKUP: &str = "forge-backup";
/// Forge inventory drift repair (`crates/install`, I1d #1062).
pub const SCHEDULE_FORGE_DOCTOR: &str = "forge-doctor";
/// Daily release back (`crates/release`, S4d #923).
pub const SCHEDULE_RELEASE_BACK: &str = "release-back";
/// Bridge periodic usage poll (`crates/bridge`, S4e #1399).
pub const SCHEDULE_USAGE_POLL: &str = "usage-poll";
/// Bridge daily report (`crates/bridge`, S4e #1399).
pub const SCHEDULE_BRIDGE_REPORT: &str = "bridge-report";
/// Bridge build-output reclaim (`crates/bridge`, S4e #1399).
pub const SCHEDULE_BRIDGE_RECLAIM: &str = "bridge-reclaim";
/// Bridge clean-tree removal (`crates/bridge`, S4e #1399).
pub const SCHEDULE_BRIDGE_CLEAN: &str = "bridge-clean";

/// Five-minute fleet-health check (`crates/gh` coordinator, hgl-ai#1423). The catalog
/// entry and the deployed schedule are registered by hgl-ai#1424, not listed in
/// [`S4_SCHEDULES`] until then.
pub const SCHEDULE_FLEET_HEALTH: &str = "fleet-health";
/// Full platform builds of the testing plan's repository.
pub const SCHEDULE_NIGHTLY: &str = "nightly-build";
/// Hourly gate wall-time report and freeze-lift page (hgl-ai#2243).
pub const SCHEDULE_GATE_SPEED: &str = "gate-speed";

/// Every canonical S4 job schedule name, in migration slice order.
pub const S4_SCHEDULES: [&str; 9] = [
    SCHEDULE_PRECHECK_HARVEST,
    SCHEDULE_BUILDER_SWEEP,
    SCHEDULE_BUILDER_PROBE,
    SCHEDULE_FORGE_BACKUP,
    SCHEDULE_RELEASE_BACK,
    SCHEDULE_USAGE_POLL,
    SCHEDULE_BRIDGE_REPORT,
    SCHEDULE_BRIDGE_RECLAIM,
    SCHEDULE_BRIDGE_CLEAN,
];

/// Validated [`TimerName`]s for every canonical S4 schedule.
pub fn s4_schedule_names() -> Vec<TimerName> {
    S4_SCHEDULES
        .iter()
        .map(|name| TimerName::new(*name).expect("canonical S4 schedule name is valid"))
        .collect()
}

/// True when `name` is one of the canonical S4 job schedules.
pub fn is_s4_schedule(name: &str) -> bool {
    S4_SCHEDULES.contains(&name)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::timer::tick_event_id;
    use crate::{EVENT_VERSION, Event, EventKind, TickEvent};

    #[test]
    fn canonical_s4_schedules_validate_and_are_distinct() {
        let names = s4_schedule_names();
        assert_eq!(names.len(), S4_SCHEDULES.len());
        let unique: BTreeSet<&str> = names.iter().map(TimerName::as_str).collect();
        assert_eq!(unique.len(), S4_SCHEDULES.len());

        for name in &names {
            assert!(is_s4_schedule(name.as_str()));
            let id = tick_event_id(name, 1_700_000_000_000_000_000, 1, 1);
            let ev = Event {
                v: EVENT_VERSION,
                id,
                at: "20261207T000000Z".into(),
                by: "scheduler".into(),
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
                tick: Some(TickEvent {
                    schedule: name.as_str().to_string(),
                    seq: 1,
                    due: "20261207T000000Z".into(),
                    not_after: "20261207T000500Z".into(),
                    manual: false,
                }),
                usage: None,
                refusal: None,
            };
            ev.check().unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        assert!(!is_s4_schedule("unknown-schedule"));
    }
}
