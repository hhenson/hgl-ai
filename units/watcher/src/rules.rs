//! Reading `doc.rules.v2` for the watcher: every limit comes from here, and none is kept
//! in code but the defaults of `hub_store` and of the size of a bucket
//! (design/v3/3-contracts.md, watcher card).

use std::collections::{BTreeMap, BTreeSet};

use chrono::TimeDelta;
use hgl_ai_kit::wait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{hub_store, readers::Placements, schema};

/// The single rules document key (`doc.rules.rules`).
pub const RULES_KEY: &str = "doc.rules.rules";

/// Parse a rules duration without overflowing chrono's signed representation.
pub fn parse_duration(raw: &str) -> Option<TimeDelta> {
    TimeDelta::from_std(hgl_ai_kit::settings::parse_duration(raw)?).ok()
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Rules {
    #[serde(default)]
    pub stall_limits: StallLimitsRaw,
    #[serde(default)]
    pub watcher: WatcherRules,
    #[serde(default)]
    pub lander: LanderRules,
    #[serde(default)]
    pub fleet: FleetRules,
    #[serde(default)]
    pub dispatch_hold: Holds,
    #[serde(default)]
    pub schedules: BTreeMap<String, ScheduleDef>,
    #[serde(default)]
    pub implementor_pool: ImplementorPool,
    #[serde(default)]
    pub repos: Vec<String>,
    #[serde(default)]
    pub freezes: BTreeMap<String, Value>,
    #[serde(default)]
    pub tasks_in_hand: Option<u64>,
    #[serde(default)]
    pub accounts: BTreeMap<String, AccountRule>,
    #[serde(default)]
    pub mix: Vec<MixRow>,
    #[serde(default)]
    pub seat: Vec<SeatRule>,
    /// `stall_limits.wait`, as the kit reads it for every unit.
    #[serde(skip)]
    pub wait: wait::Limits,
}

/// Effective operating settings for the watcher.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WatcherRules {
    pub placements: Placements,
    #[serde(deserialize_with = "positive_u32")]
    pub largest: u32,
    #[serde(deserialize_with = "positive_u32")]
    pub reopen_after: u32,
    #[serde(deserialize_with = "positive_u32")]
    pub wait: u32,
}

fn positive_u32<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    let value = f64::deserialize(deserializer)?;
    if (1.0..=f64::from(u32::MAX)).contains(&value) && value.fract() == 0.0 {
        return Ok(value as u32);
    }
    Err(serde::de::Error::custom(
        "expected a positive 32-bit integer",
    ))
}

fn optional_positive_u32<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<u32>, D::Error> {
    positive_u32(deserializer).map(Some)
}

impl WatcherRules {
    pub(crate) fn with_placement_fallback(&mut self, fallback: &Placements) {
        let live = std::mem::take(&mut self.placements);
        self.placements = fallback.clone();
        for (host, units) in live {
            self.placements.entry(host).or_default().extend(units);
        }
    }
}

impl Default for WatcherRules {
    fn default() -> Self {
        Self {
            placements: Placements::new(),
            largest: 5,
            reopen_after: 30,
            wait: 300,
        }
    }
}

impl Rules {
    pub fn from_value(value: &Value) -> Result<Self, String> {
        if !schema::accepts("doc.rules.v2", value) {
            return Err("not doc.rules.v2".into());
        }
        for name in [
            "stale_bridge",
            "stuck_bridge",
            "queued_build",
            "shutdown_requeues",
            "turn_timeout",
            "turns_at_limit_period",
            "ready_stalled",
            "operator_silent",
            "nightly",
            "controller_inbox_overdue",
            "controller_inbox_alert_every",
            "idle_intake_controller",
            "idle_intake_owner",
            "disk_alert_every",
            "bucket_alert_every",
            "scheduler_stale",
            "schedule_missed",
            "restart_hold",
            "reboot_pending",
            "reader_stopped",
            "forge_aside",
            "handover",
            "unbound_work",
            "bound_after_task",
            "round_end_owed",
            "hub_store_full_within",
            "hub_store_growth_over",
        ] {
            if value["stall_limits"][name]
                .as_str()
                .is_some_and(|raw| parse_duration(raw).is_none())
            {
                return Err(format!(
                    "stall_limits.{name} is outside the supported duration range"
                ));
            }
        }
        let mut rules: Self = serde_json::from_value(value.clone())
            .map_err(|e| format!("invalid doc.rules.v2: {e}"))?;
        rules.wait = wait::Limits::of(value);
        Ok(rules)
    }

    pub fn limits(&self) -> Limits {
        let s = &self.stall_limits;
        let dur = |raw: &Option<String>| raw.as_deref().and_then(parse_duration);
        Limits {
            stale_bridge: dur(&s.stale_bridge),
            stuck_bridge: dur(&s.stuck_bridge),
            queued_build: dur(&s.queued_build),
            shutdown_requeues: dur(&s.shutdown_requeues),
            turn_timeout: dur(&s.turn_timeout),
            turns_at_limit: s.turns_at_limit,
            turns_at_limit_period: dur(&s.turns_at_limit_period),
            ready_stalled: dur(&s.ready_stalled),
            operator_silent: dur(&s.operator_silent),
            controller_inbox_overdue: dur(&s.controller_inbox_overdue),
            controller_inbox_alert_every: dur(&s.controller_inbox_alert_every),
            idle_intake_controller: dur(&s.idle_intake_controller),
            idle_intake_owner: dur(&s.idle_intake_owner),
            disk_alert_every: dur(&s.disk_alert_every),
            min_free_gb: s.min_free_gb,
            target_budget_gb: s.target_budget_gb,
            scheduler_stale: dur(&s.scheduler_stale),
            schedule_missed: dur(&s.schedule_missed),
            restart_hold: dur(&s.restart_hold),
            reboot_pending: dur(&s.reboot_pending),
            reader_stopped: dur(&s.reader_stopped),
            forge_aside: dur(&s.forge_aside),
            handover: dur(&s.handover),
            unbound_work: dur(&s.unbound_work),
            bound_after_task: dur(&s.bound_after_task),
            round_end_owed: dur(&s.round_end_owed),
            hub_store: hub_store::Limits::of(
                s.hub_store_percent,
                s.hub_store_critical_percent,
                dur(&s.hub_store_full_within),
                dur(&s.hub_store_growth_over),
            ),
            priority_idle: self
                .fleet
                .priority_idle_minutes
                .filter(|&m| m > 0)
                .map(|m| TimeDelta::minutes(i64::from(m))),
            idle_intake: self
                .fleet
                .idle_intake_minutes
                .filter(|&m| m > 0)
                .map(|m| TimeDelta::minutes(i64::from(m))),
        }
    }

    pub fn controller_name(&self) -> &str {
        self.seat
            .iter()
            .find(|s| s.role == "controller")
            .map_or("controller", |s| s.name.as_str())
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct LanderRules {
    #[serde(default)]
    pub review_wait: BTreeMap<String, u64>,
}

impl LanderRules {
    pub fn review_wait(&self, repo: &str) -> Option<TimeDelta> {
        let minutes = *self.review_wait.get(repo)?;
        let minutes = i64::try_from(minutes).unwrap_or(i64::MAX);
        Some(TimeDelta::try_minutes(minutes).unwrap_or(TimeDelta::MAX))
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct StallLimitsRaw {
    pub stale_bridge: Option<String>,
    pub stuck_bridge: Option<String>,
    pub queued_build: Option<String>,
    pub shutdown_requeues: Option<String>,
    pub turn_timeout: Option<String>,
    #[serde(default, deserialize_with = "optional_positive_u32")]
    pub turns_at_limit: Option<u32>,
    pub turns_at_limit_period: Option<String>,
    pub ready_stalled: Option<String>,
    pub operator_silent: Option<String>,
    pub controller_inbox_overdue: Option<String>,
    pub controller_inbox_alert_every: Option<String>,
    pub idle_intake_controller: Option<String>,
    pub idle_intake_owner: Option<String>,
    pub disk_alert_every: Option<String>,
    pub min_free_gb: Option<u64>,
    pub target_budget_gb: Option<u64>,
    pub scheduler_stale: Option<String>,
    pub schedule_missed: Option<String>,
    pub restart_hold: Option<String>,
    pub reboot_pending: Option<String>,
    pub reader_stopped: Option<String>,
    pub forge_aside: Option<String>,
    pub handover: Option<String>,
    pub unbound_work: Option<String>,
    pub bound_after_task: Option<String>,
    pub round_end_owed: Option<String>,
    pub hub_store_percent: Option<u64>,
    pub hub_store_critical_percent: Option<u64>,
    pub hub_store_full_within: Option<String>,
    pub hub_store_growth_over: Option<String>,
    #[serde(default)]
    bucket_keys: PerUnit,
    #[serde(default)]
    bucket_gb: PerUnit,
    bucket_alert_every: Option<String>,
}

/// A limit for all units, and the values of named ones.
#[derive(Debug, Clone, Default, Deserialize)]
struct PerUnit {
    #[serde(default, deserialize_with = "optional_positive_u32")]
    all: Option<u32>,
    #[serde(default)]
    units: BTreeMap<String, PositiveU32>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
struct PositiveU32(#[serde(deserialize_with = "positive_u32")] u32);

impl PerUnit {
    fn of(&self, unit: &str) -> Option<u32> {
        self.units.get(unit).map(|n| n.0)
    }
}

/// The defaults are those of the contract, `contracts/README.md`, "The size of a bucket".
impl StallLimitsRaw {
    /// The most keys that the bucket of `unit` may have.
    pub fn bucket_keys(&self, unit: &str) -> u64 {
        let rows = &self.bucket_keys;
        rows.of(unit).or(rows.all).unwrap_or(150_000).into()
    }

    /// The most decimal GB that the bucket of `unit` may have. `all` is not for `state`.
    pub fn bucket_gb(&self, unit: &str) -> u64 {
        let rows = &self.bucket_gb;
        let other = match unit {
            "state" => 40,
            _ => rows.all.unwrap_or(10),
        };
        rows.of(unit).unwrap_or(other).into()
    }

    pub fn bucket_alert_every(&self) -> TimeDelta {
        let set = self.bucket_alert_every.as_deref().and_then(parse_duration);
        set.unwrap_or(TimeDelta::days(1))
    }
}

/// Resolved stall limits from `doc.rules.v2`. Absent rows mean no limit is set, but for
/// those of `hub_store`, which have defaults. The limits of a bucket are
/// read from [`StallLimitsRaw`], by unit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Limits {
    pub stale_bridge: Option<TimeDelta>,
    pub stuck_bridge: Option<TimeDelta>,
    pub queued_build: Option<TimeDelta>,
    pub shutdown_requeues: Option<TimeDelta>,
    pub turn_timeout: Option<TimeDelta>,
    pub turns_at_limit: Option<u32>,
    pub turns_at_limit_period: Option<TimeDelta>,
    pub ready_stalled: Option<TimeDelta>,
    pub operator_silent: Option<TimeDelta>,
    pub controller_inbox_overdue: Option<TimeDelta>,
    pub controller_inbox_alert_every: Option<TimeDelta>,
    pub idle_intake_controller: Option<TimeDelta>,
    pub idle_intake_owner: Option<TimeDelta>,
    pub disk_alert_every: Option<TimeDelta>,
    pub min_free_gb: Option<u64>,
    pub target_budget_gb: Option<u64>,
    pub scheduler_stale: Option<TimeDelta>,
    pub schedule_missed: Option<TimeDelta>,
    pub restart_hold: Option<TimeDelta>,
    pub reboot_pending: Option<TimeDelta>,
    pub reader_stopped: Option<TimeDelta>,
    pub forge_aside: Option<TimeDelta>,
    pub handover: Option<TimeDelta>,
    pub unbound_work: Option<TimeDelta>,
    pub bound_after_task: Option<TimeDelta>,
    pub round_end_owed: Option<TimeDelta>,
    pub hub_store: hub_store::Limits,
    pub priority_idle: Option<TimeDelta>,
    pub idle_intake: Option<TimeDelta>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct FleetRules {
    #[serde(default)]
    pub bridge_hosts: BTreeMap<String, BTreeSet<String>>,
    #[serde(default)]
    pub builder_drains: BTreeMap<String, String>,
    #[serde(default)]
    pub open_prs: BTreeMap<String, u32>,
    #[serde(default)]
    pub priority_idle_minutes: Option<u32>,
    #[serde(default)]
    pub idle_intake_minutes: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ImplementorPool {
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Holds {
    #[serde(default)]
    pub next: u64,
    #[serde(default)]
    pub holds: Vec<Hold>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    pub id: u64,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub seats: Vec<String>,
    pub reason: String,
    pub by: String,
    pub at: String,
    #[serde(default)]
    pub until: Option<String>,
    #[serde(default)]
    pub restart: bool,
    #[serde(default)]
    pub covers: Option<HoldCovers>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldCovers {
    pub kind: String,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub task: Option<TaskRef>,
    #[serde(default)]
    pub seat: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TaskRef {
    pub repo: String,
    pub issue: u64,
}

impl Hold {
    /// Whether this v2/v3 hold covers a standing seat on `host`.
    pub fn covers_seat(&self, host: &str, seat: &str, controller: &str) -> bool {
        if let Some(covers) = &self.covers {
            return match covers.kind.as_str() {
                "fleet" => true,
                "host" => covers.host.as_deref() == Some(host),
                "seat" => covers
                    .seat
                    .as_ref()
                    .and_then(|s| s["name"].as_str())
                    .is_some_and(|name| name == seat),
                _ => false,
            };
        }
        if self.host.as_deref().is_some_and(|h| h != host) {
            return false;
        }
        if self.restart {
            return true;
        }
        if self.seats.is_empty() {
            seat != controller
        } else {
            self.seats.iter().any(|s| s == seat)
        }
    }

    /// Whether this hold stops binding a worker of `role` for `task`.
    pub fn covers_work(&self, task: &TaskRef, role: &str) -> bool {
        if let Some(covers) = &self.covers {
            return match covers.kind.as_str() {
                "fleet" => true,
                "role" => covers.role.as_deref() == Some(role),
                "task" => covers.task.as_ref() == Some(task),
                _ => false,
            };
        }
        self.host.is_none() && self.seats.is_empty() && !self.restart
    }

    pub fn describe(&self) -> String {
        let scope = if self.seats.is_empty() {
            "every seat".to_owned()
        } else {
            format!("seats {}", self.seats.join(", "))
        };
        let on = match &self.host {
            Some(host) => format!(" on {host}"),
            None => String::new(),
        };
        format!(
            "#{} {scope}{on}: {} (by {} at {})",
            self.id, self.reason, self.by, self.at
        )
    }
}

impl Holds {
    pub fn holding(&self, host: &str, seat: &str, controller: &str) -> Option<&Hold> {
        self.holds
            .iter()
            .find(|h| h.covers_seat(host, seat, controller))
    }

    pub fn holding_work(&self, task: &TaskRef, role: &str) -> Option<&Hold> {
        self.holds.iter().find(|h| h.covers_work(task, role))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ScheduleDef {
    pub spec: ScheduleSpec,
    pub at: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ScheduleSpec {
    pub schedule: ScheduleKind,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleKind {
    Every { period: i64, offset: i64 },
    At { at: i64 },
    Cron {},
    Window {},
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AccountRule {
    #[serde(default)]
    pub workers: Option<u64>,
    #[serde(default)]
    pub models: BTreeMap<String, ModelLimit>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ModelLimit {
    pub workers: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MixRow {
    pub role: String,
    #[serde(default)]
    pub models: Vec<MixOffer>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MixOffer {
    pub model: String,
    #[serde(default)]
    pub accounts: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SeatRule {
    pub name: String,
    pub role: String,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watcher_decodes_whole_valued_numbers() {
        let value = serde_json::json!({"watcher": {
            "largest": 5.0, "reopen_after": 30.0, "wait": 4294967295.0
        }});
        let settings = Rules::from_value(&value).unwrap().watcher;
        assert_eq!(
            (settings.largest, settings.reopen_after, settings.wait),
            (5, 30, u32::MAX)
        );
    }

    #[test]
    fn rejects_unrepresentable_configured_limit_by_name() {
        let value = serde_json::json!({
            "stall_limits": { "scheduler_stale": "9999999999999999s" }
        });
        assert!(schema::accepts("doc.rules.v2", &value));
        let error = Rules::from_value(&value).unwrap_err();
        assert!(error.contains("stall_limits.scheduler_stale"), "{error}");
    }

    #[test]
    fn parses_v2_duration_forms() {
        assert_eq!(parse_duration("30s"), Some(TimeDelta::seconds(30)));
        assert_eq!(parse_duration("5m"), Some(TimeDelta::minutes(5)));
        assert_eq!(parse_duration("2h"), Some(TimeDelta::hours(2)));
        assert_eq!(parse_duration("1d"), Some(TimeDelta::days(1)));
        assert_eq!(parse_duration(" 120 "), Some(TimeDelta::seconds(120)));
        assert_eq!(parse_duration("0s"), Some(TimeDelta::zero()));
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("5w"), None);
        assert_eq!(parse_duration("-5m"), None);
    }
}
