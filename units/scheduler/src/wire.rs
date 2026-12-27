//! The scheduler's wire records, names and limits (moved from v2
//! `crates/proto/src/timer/wire.rs` and `TickEvent` from `crates/proto/src/events.rs`
//! at `96f595fd`). Pure: no I/O and no clock; a time is passed in.

use std::fmt;
use std::str::FromStr;
use std::sync::LazyLock;

use chrono::{DateTime, TimeZone, Utc};
use hgl_ai_kit::clock::{parse_stamp, utc_stamp};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::schedule::{Schedule, Secs};

// ---- Limits & defaults --------------------------------------------------------------

/// Shortest period a schedule may have: 10 s.
pub const MIN_PERIOD: Secs = 10;
/// Default catch-up grace window: 5 min.
pub const DEFAULT_GRACE: Secs = 300;
/// Default tick freshness window (`not_after = fired_at + not_after_secs`): 5 min.
pub const DEFAULT_NOT_AFTER: Secs = 300;
/// Scheduler heartbeat cadence: every 30 s.
pub const HB_EVERY: Secs = 30;
/// Heartbeat age past which the watcher marks the scheduler stale: 2 min.
pub const HB_STALE: Secs = 120;
/// Maximum age of a manual trigger request before the scheduler refuses it as late: 5 min.
pub const TRIGGER_MAX_AGE: Secs = 300;
/// Lease TTL for `doc.scheduler.lease`: 60 s.
pub const LEASE_TTL: Secs = 60;
/// How often the live loop proactively refreshes the generator lease.
pub const LEASE_REFRESH_EVERY: Secs = 10;

/// The rules document read for schedule rows (`doc.rules.v2`).
pub const RULES_DOC: &str = "doc.rules.rules";
/// Private fenced generator lease and state vault (`doc.scheduler.lease`).
pub const LEASE_DOC: &str = "doc.scheduler.lease";
/// Public heartbeat document (`doc.scheduler.heartbeat.v1`).
pub const HB_DOC: &str = "doc.scheduler.heartbeat";
/// Prefix of per-schedule runtime state documents (`doc.scheduler.schedule.<name>`).
pub const STATE_DOC_PREFIX: &str = "doc.scheduler.schedule.";
/// Prefix of manual trigger queue documents (`doc.scheduler.trigger.<name>`).
pub const TRIGGER_DOC_PREFIX: &str = "doc.scheduler.trigger.";
/// Event kind of published ticks (`evt.scheduler.tick.v1`).
pub const TICK_KIND: &str = "evt.scheduler.tick";
/// Request kind of manual triggers (`req.scheduler.trigger.v1`).
pub const TRIGGER_KIND: &str = "req.scheduler.trigger";

/// A bucket's identity: its stream's creation time in Unix nanoseconds.
/// Two creations in one second differ.
pub type Created = i128;

// ---- Names --------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    #[error("invalid timer name {0:?}")]
    TimerName(String),
}

static TIMER_NAME_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_=-]{0,63}$").unwrap());

/// A schedule's name: one token, at most 64 characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TimerName(String);

impl TimerName {
    pub fn new(s: impl Into<String>) -> Result<Self, WireError> {
        let s = s.into();
        if TIMER_NAME_RE.is_match(&s) {
            Ok(TimerName(s))
        } else {
            Err(WireError::TimerName(s))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for TimerName {
    type Error = WireError;
    fn try_from(s: String) -> Result<Self, WireError> {
        TimerName::new(s)
    }
}

impl From<TimerName> for String {
    fn from(n: TimerName) -> String {
        n.0
    }
}

impl FromStr for TimerName {
    type Err = WireError;
    fn from_str(s: &str) -> Result<Self, WireError> {
        TimerName::new(s)
    }
}

impl fmt::Display for TimerName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Document name of a schedule's runtime state: `doc.scheduler.schedule.<name>`.
pub fn schedule_state_doc(name: &TimerName) -> String {
    format!("{STATE_DOC_PREFIX}{name}")
}

/// Document name of a schedule’s manual trigger queue: `doc.scheduler.trigger.<name>`.
pub fn schedule_trigger_doc(name: &TimerName) -> String {
    format!("{TRIGGER_DOC_PREFIX}{name}")
}

/// Format Unix seconds as the protocol's compact UTC stamp (`YYYYMMDDTHHMMSSZ`).
pub fn secs_to_stamp(t: Secs) -> String {
    let dt = Utc
        .timestamp_opt(t, 0)
        .single()
        .unwrap_or(DateTime::<Utc>::MIN_UTC);
    utc_stamp(dt)
}

/// Normalize an instance label to satisfy `doc.scheduler.heartbeat.v1` (1..=128 chars).
pub fn normalize_instance(instance: &str) -> String {
    let trimmed = instance.trim();
    if trimmed.is_empty() {
        "scheduler".to_string()
    } else {
        trimmed.chars().take(128).collect()
    }
}

/// Deterministic, collision-free `env.id` for a tick (`[A-Za-z0-9_-]`, <= 160 bytes).
/// Mixes the schedule name, the scheduler bucket creation time (`created`), the
/// per-registration monotonic generation (`generation`), and the per-registration sequence
/// (`seq`), so removing and recreating a schedule under the same name never reuses an
/// event id within JetStream's duplicate window while retrying the same `PendingTick`
/// still deduplicates cleanly by `Nats-Msg-Id`.
pub fn tick_event_id(name: &TimerName, created: Created, generation: u64, seq: u64) -> String {
    let raw = name.as_str();
    let escaped = if raw.contains(['=', '_']) {
        let mut s = String::with_capacity(raw.len() + 8);
        for ch in raw.chars() {
            match ch {
                '_' => s.push_str("__"),
                '=' => s.push_str("_e_"),
                c => s.push(c),
            }
        }
        if s.len() <= 64 {
            s
        } else {
            let prefix: String = raw
                .chars()
                .take(40)
                .map(|c| if c == '=' { '_' } else { c })
                .collect();
            let digest: String = Sha256::digest(raw.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            format!("{prefix}_h_{}", &digest[..16])
        }
    } else {
        raw.to_string()
    };
    let created_tok = if created < 0 {
        format!("n{}", created.unsigned_abs())
    } else {
        created.to_string()
    };
    format!("tick-{escaped}-{created_tok}-g{generation}-{seq}")
}

// ---- Wire records -------------------------------------------------------------------

/// Where a schedule was registered from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Hash)]
#[serde(rename_all = "lowercase")]
pub enum ScheduleSource {
    Rules,
    Config,
    Dynamic,
}

impl fmt::Display for ScheduleSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ScheduleSource::Rules => f.write_str("rules"),
            ScheduleSource::Config => f.write_str("config"),
            ScheduleSource::Dynamic => f.write_str("dynamic"),
        }
    }
}

/// A schedule's timing specification (ticks only: no delivery, no claims, no outcomes).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct ScheduleSpec {
    pub schedule: Schedule,
    /// How long a published tick remains fresh (`not_after = fired_at + not_after`).
    pub not_after: Secs,
    /// Maximum lateness for a catch-up tick; slots older than this are skipped and counted.
    pub grace: Secs,
}

impl ScheduleSpec {
    pub fn check(&self) -> Result<(), String> {
        if self.not_after <= 0 {
            return Err("not_after must be positive".into());
        }
        if self.grace < 0 {
            return Err("grace must not be negative".into());
        }
        match &self.schedule {
            Schedule::Every { period, .. } => {
                if *period < MIN_PERIOD {
                    return Err(format!("period must be at least {MIN_PERIOD}s"));
                }
            }
            Schedule::After { .. } => {
                return Err(
                    "fixed-delay `after` schedules are not supported by the ticks-only scheduler"
                        .into(),
                );
            }
            Schedule::Cron(_) | Schedule::At { .. } | Schedule::Window(_) => {}
        }
        Ok(())
    }
}

/// Schedule definition row in `doc.rules.v2` (`schedules.<name>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleDef {
    pub name: TimerName,
    pub spec: ScheduleSpec,
    /// Who added or updated this schedule.
    pub by: String,
    /// UTC stamp (`YYYYMMDDTHHMMSSZ`) when added or updated.
    pub at: String,
}

impl ScheduleDef {
    pub fn check(&self) -> Result<(), String> {
        self.spec.check()?;
        if self.by.is_empty() || self.by.len() > 64 {
            return Err("schedule author must be 1 to 64 bytes".into());
        }
        if parse_stamp(&self.at).is_none() {
            return Err(format!("invalid stamp {:?}", self.at));
        }
        Ok(())
    }
}

/// Body of `req.scheduler.trigger.v1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerBody {
    pub schedule: TimerName,
    pub by: String,
}

impl TriggerBody {
    pub fn check(&self) -> Result<(), String> {
        if self.by.is_empty() || self.by.chars().count() > 64 {
            return Err("trigger author must be 1 to 64 characters".into());
        }
        Ok(())
    }
}

/// Manual trigger request (v2's `TriggerRequest`, fed from `req.scheduler.trigger.v1`'s
/// envelope `id` and `time` together with its body `by`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerRequest {
    /// Unique request id; the scheduler records processed IDs per schedule so
    /// restarts never double-fire a trigger.
    pub id: String,
    /// Who requested the trigger.
    pub by: String,
    /// UTC stamp (`YYYYMMDDTHHMMSSZ`) when requested.
    pub at: String,
}

impl TriggerRequest {
    pub fn check(&self) -> Result<(), String> {
        let id_ok = !self.id.is_empty()
            && self.id.len() <= 160
            && self
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
        if !id_ok {
            return Err(format!("invalid trigger id {:?}", self.id));
        }
        if self.by.is_empty() || self.by.chars().count() > 64 {
            return Err("trigger author must be 1 to 64 characters".into());
        }
        if parse_stamp(&self.at).is_none() {
            return Err(format!("invalid stamp {:?}", self.at));
        }
        Ok(())
    }
}

/// Operator attribution travels with the pending tick through crash recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attribution {
    pub manual_id: String,
    pub by: String,
    pub reason: String,
}

impl Attribution {
    /// Identify the operator call independently of the event's sequence number.
    pub fn new(name: &TimerName, now: Secs, by: &str, reason: String) -> Self {
        let key = serde_json::to_vec(&(name, now, by, &reason)).expect("serializable tick key");
        Self {
            manual_id: format!("manual-{:x}", Sha256::digest(key)),
            by: by.into(),
            reason,
        }
    }
}

/// Body of `evt.scheduler.tick.v1` (moved from v2 `crates/proto/src/events.rs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TickEvent {
    pub schedule: String,
    pub seq: u64,
    pub due: String,
    pub not_after: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub manual: bool,
    #[serde(flatten)]
    pub operator: Option<Attribution>,
}

/// `doc.scheduler.heartbeat.v1`: the scheduler's heartbeat, written every 30 s while
/// holding the generator lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Hash)]
pub struct Hb {
    /// The scheduler's instance: `<host>:<pid>`, clamped to 1..=128 chars.
    pub instance: String,
    /// The token (generation) of `doc.scheduler.lease` it holds.
    pub lease: u64,
    /// UTC stamp (`YYYYMMDDTHHMMSSZ`) when this heartbeat was written.
    pub at: String,
    /// Counts of registered, armed (future `next`) and overdue (`next <= at`) schedules.
    pub schedules: u64,
    pub armed: u64,
    pub overdue: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema;

    #[test]
    fn timer_names_validate() {
        for name in [
            "a".to_string(),
            "watch".to_string(),
            "precheck-harvest".to_string(),
            "job=2ecore".to_string(),
            "check_blocked_seat_=_or-".to_string(),
            "x".repeat(64),
        ] {
            let n = TimerName::new(name.clone()).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(n.as_str(), name.as_str());
            assert_eq!(n.to_string(), name);
        }
        for name in [
            String::new(),
            "A".to_string(),
            ".hidden".to_string(),
            "-lead".to_string(),
            "=lead".to_string(),
            "has space".to_string(),
            "x".repeat(65),
        ] {
            assert!(TimerName::new(&name).is_err(), "{name:?}");
        }
    }

    #[test]
    fn tick_event_ids_are_valid_event_ids_and_collision_free() {
        let a = TimerName::new("foo_bar").unwrap();
        let b = TimerName::new("foo=bar").unwrap();
        let long_eq = TimerName::new(format!("a{}", "=".repeat(63))).unwrap();
        let id_a = tick_event_id(&a, 1_700_000_000_000_000_000, 1, 1);
        let id_b = tick_event_id(&b, 1_700_000_000_000_000_000, 1, 1);
        let id_a_recreated = tick_event_id(&a, 1_700_000_000_000_000_000, 2, 1);
        let id_long = tick_event_id(&long_eq, i128::MIN, u64::MAX, u64::MAX);
        assert_ne!(id_a, id_b);
        assert_ne!(
            id_a, id_a_recreated,
            "recreating a schedule under the same name gets a fresh generation and distinct event id"
        );
        assert!(id_long.len() <= 160, "len={}", id_long.len());
        let body = serde_json::to_value(TickEvent {
            schedule: "watch".into(),
            seq: 1,
            due: "20261206T120000Z".into(),
            not_after: "20261206T120500Z".into(),
            manual: false,
            operator: None,
        })
        .unwrap();
        assert!(schema::accepts("evt.scheduler.tick.v1", &body));
        for id in [&id_a, &id_b, &id_a_recreated, &id_long] {
            assert!(hgl_ai_kit::hub::is_id(id), "{id}");
        }
    }

    #[test]
    fn schedule_spec_validates_period_grace_and_not_after() {
        let ok = ScheduleSpec {
            schedule: Schedule::Every {
                period: MIN_PERIOD,
                offset: 0,
            },
            not_after: 60,
            grace: 0,
        };
        assert!(ok.check().is_ok());

        let too_fast = ScheduleSpec {
            schedule: Schedule::Every {
                period: MIN_PERIOD - 1,
                offset: 0,
            },
            ..ok.clone()
        };
        assert!(too_fast.check().is_err());

        let after_disallowed = ScheduleSpec {
            schedule: Schedule::After {
                period: 60,
                first: 10,
            },
            ..ok.clone()
        };
        assert!(after_disallowed.check().is_err());

        let bad_not_after = ScheduleSpec {
            not_after: 0,
            ..ok.clone()
        };
        assert!(bad_not_after.check().is_err());

        let bad_grace = ScheduleSpec { grace: -1, ..ok };
        assert!(bad_grace.check().is_err());
    }

    #[test]
    fn wire_records_round_trip_as_json() {
        let def = ScheduleDef {
            name: TimerName::new("watch").unwrap(),
            spec: ScheduleSpec {
                schedule: Schedule::Every {
                    period: 300,
                    offset: 0,
                },
                not_after: 300,
                grace: 300,
            },
            by: "controller".into(),
            at: "20261206T120000Z".into(),
        };
        def.check().unwrap();
        let json = serde_json::to_string(&def).unwrap();
        assert_eq!(serde_json::from_str::<ScheduleDef>(&json).unwrap(), def);

        let trig = TriggerRequest {
            id: "trig-20261206T120000Z-1".into(),
            by: "owner".into(),
            at: "20261206T120000Z".into(),
        };
        trig.check().unwrap();
        let json = serde_json::to_string(&trig).unwrap();
        assert_eq!(serde_json::from_str::<TriggerRequest>(&json).unwrap(), trig);

        let hb = Hb {
            instance: "host-1:42".into(),
            lease: 7,
            at: "20261219T003000Z".into(),
            schedules: 3,
            armed: 2,
            overdue: 1,
        };
        let value = serde_json::to_value(&hb).unwrap();
        assert!(schema::accepts("doc.scheduler.heartbeat.v1", &value));
        assert_eq!(serde_json::from_value::<Hb>(value).unwrap(), hb);
    }
}
