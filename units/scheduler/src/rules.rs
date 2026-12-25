//! Reading and validating schedules from `doc.rules.v2` (`schedules` section).
//! Replaces v2's `crates/config/src/scheduler.rs` (at `96f595fd`), keeping the
//! conversion to [`DesiredSchedule`] while taking rows from `doc.rules.rules`.

use std::collections::BTreeSet;

use hgl_ai_kit::clock::parse_stamp;
use serde_json::Value;

use crate::engine::DesiredSchedule;
use crate::schema;
use crate::wire::{ScheduleDef, ScheduleSource, TimerName};

/// Snapshot of schedule definitions read from `doc.rules.rules`.
/// Keys that exist in `schedules` but fail decoding, key/name match or spec validation
/// are recorded in `malformed` so scheduler reconciliation preserves their existing
/// `doc.scheduler.schedule.<name>` state instead of deleting it and resetting `seq`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScheduleDefsSnapshot {
    pub valid: Vec<ScheduleDef>,
    pub malformed: BTreeSet<TimerName>,
}

impl ScheduleDefsSnapshot {
    /// Convert all valid schedule definitions into [`DesiredSchedule`] values.
    pub fn desired_schedules(&self) -> Vec<DesiredSchedule> {
        self.valid.iter().map(desired_from_def).collect()
    }
}

/// Convert one validated [`ScheduleDef`] from `doc.rules.v2` into a [`DesiredSchedule`].
pub fn desired_from_def(def: &ScheduleDef) -> DesiredSchedule {
    let registered_at = parse_stamp(&def.at).map(|dt| dt.timestamp());
    DesiredSchedule {
        name: def.name.clone(),
        source: ScheduleSource::Rules,
        spec: def.spec.clone(),
        registered_at,
    }
}

/// Extract schedules from a `doc.rules.v2` document, tolerating individual malformed rows
/// by placing their names into [`ScheduleDefsSnapshot::malformed`].
pub fn snapshot_from_rules(doc: &Value) -> Result<ScheduleDefsSnapshot, String> {
    let obj = doc
        .as_object()
        .ok_or_else(|| "doc.rules.rules must be a JSON object".to_string())?;
    let Some(raw_schedules) = obj.get("schedules") else {
        return Ok(ScheduleDefsSnapshot::default());
    };
    let map = raw_schedules
        .as_object()
        .ok_or_else(|| "doc.rules.schedules must be a JSON object".to_string())?;
    let mut out = ScheduleDefsSnapshot::default();
    for (raw_key, val) in map {
        let Ok(key_name) = TimerName::new(raw_key) else {
            tracing::warn!(key = %raw_key, "skipping schedule with invalid key name");
            continue;
        };
        match serde_json::from_value::<ScheduleDef>(val.clone()) {
            Ok(def) if def.name == key_name && def.check().is_ok() => out.valid.push(def),
            Ok(def) if def.name != key_name => {
                tracing::warn!(
                    key = %key_name,
                    name = %def.name,
                    "skipping schedule whose name does not match its key"
                );
                out.malformed.insert(key_name);
            }
            Ok(_) => {
                tracing::warn!(key = %key_name, "skipping invalid schedule definition");
                out.malformed.insert(key_name);
            }
            Err(e) => {
                tracing::warn!(
                    key = %key_name,
                    error = %e,
                    "skipping malformed schedule definition"
                );
                out.malformed.insert(key_name);
            }
        }
    }
    out.valid.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Strictly validate a `doc.rules.v2` document against its schema and convert all
/// schedules to [`DesiredSchedule`]. Used by contract tests and strict validation.
pub fn validate_rules_doc(doc: &Value) -> Result<Vec<DesiredSchedule>, String> {
    if !schema::accepts("doc.rules.v2", doc) {
        return Err("doc.rules.v2 schema rejected document".into());
    }
    let Some(raw_schedules) = doc.get("schedules") else {
        return Ok(Vec::new());
    };
    let map = raw_schedules
        .as_object()
        .ok_or_else(|| "doc.rules.schedules must be an object".to_string())?;
    let mut out = Vec::with_capacity(map.len());
    for (raw_key, val) in map {
        let key_name =
            TimerName::new(raw_key).map_err(|e| format!("doc.rules.schedules: {e}"))?;
        let def: ScheduleDef = serde_json::from_value(val.clone())
            .map_err(|e| format!("doc.rules.schedules.{key_name}: {e}"))?;
        if def.name != key_name {
            return Err(format!(
                "doc.rules.schedules.{key_name}: name {:?} does not match key",
                def.name.as_str()
            ));
        }
        def.check()
            .map_err(|e| format!("doc.rules.schedules.{key_name}: {e}"))?;
        out.push(desired_from_def(&def));
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::schedule::Schedule;

    #[test]
    fn rules_parses_and_validates_scheduler_schedules() {
        let doc = json!({
            "schedules": {
                "watch": {
                    "name": "watch",
                    "spec": {
                        "schedule": { "every": { "period": 300, "offset": 0 } },
                        "grace": 60,
                        "not_after": 120
                    },
                    "by": "owner",
                    "at": "20261206T120000Z"
                },
                "digest": {
                    "name": "digest",
                    "spec": {
                        "schedule": { "cron": { "expr": "0 * * * *", "tz": "UTC" } },
                        "grace": 300,
                        "not_after": 300
                    },
                    "by": "owner",
                    "at": "20261206T120000Z"
                },
                "once": {
                    "name": "once",
                    "spec": {
                        "schedule": { "at": { "at": 1_796_644_800 } },
                        "grace": 0,
                        "not_after": 300
                    },
                    "by": "owner",
                    "at": "20261206T120000Z"
                }
            }
        });
        let desired = validate_rules_doc(&doc).unwrap();
        assert_eq!(desired.len(), 3);
        assert_eq!(desired[0].name.as_str(), "digest");
        assert_eq!(desired[0].source, ScheduleSource::Rules);
        assert!(matches!(desired[0].spec.schedule, Schedule::Cron(_)));
        assert_eq!(desired[1].name.as_str(), "once");
        assert_eq!(desired[1].spec.grace, 0);
        assert_eq!(desired[2].name.as_str(), "watch");
        assert_eq!(desired[2].spec.grace, 60);
        assert_eq!(desired[2].spec.not_after, 120);
    }

    #[test]
    fn rejects_invalid_scheduler_entries() {
        for bad in [
            // Period below MIN_PERIOD
            json!({
                "schedules": {
                    "a": {
                        "name": "a",
                        "spec": {
                            "schedule": { "every": { "period": 5, "offset": 0 } },
                            "grace": 60,
                            "not_after": 60
                        },
                        "by": "owner",
                        "at": "20261206T120000Z"
                    }
                }
            }),
            // Bad cron timezone
            json!({
                "schedules": {
                    "a": {
                        "name": "a",
                        "spec": {
                            "schedule": { "cron": { "expr": "0 * * * *", "tz": "No/Zone" } },
                            "grace": 60,
                            "not_after": 60
                        },
                        "by": "owner",
                        "at": "20261206T120000Z"
                    }
                }
            }),
            // Zero not_after
            json!({
                "schedules": {
                    "a": {
                        "name": "a",
                        "spec": {
                            "schedule": { "every": { "period": 60, "offset": 0 } },
                            "grace": 60,
                            "not_after": 0
                        },
                        "by": "owner",
                        "at": "20261206T120000Z"
                    }
                }
            }),
            // Mismatched key and name
            json!({
                "schedules": {
                    "a": {
                        "name": "b",
                        "spec": {
                            "schedule": { "every": { "period": 60, "offset": 0 } },
                            "grace": 60,
                            "not_after": 60
                        },
                        "by": "owner",
                        "at": "20261206T120000Z"
                    }
                }
            }),
            // Disallowed after form
            json!({
                "schedules": {
                    "a": {
                        "name": "a",
                        "spec": {
                            "schedule": { "after": { "period": 60, "first": 10 } },
                            "grace": 60,
                            "not_after": 60
                        },
                        "by": "owner",
                        "at": "20261206T120000Z"
                    }
                }
            }),
            // Negative grace
            json!({
                "schedules": {
                    "a": {
                        "name": "a",
                        "spec": {
                            "schedule": { "every": { "period": 60, "offset": 0 } },
                            "grace": -1,
                            "not_after": 60
                        },
                        "by": "owner",
                        "at": "20261206T120000Z"
                    }
                }
            }),
        ] {
            assert!(validate_rules_doc(&bad).is_err(), "{bad}");
        }

        // snapshot_from_rules preserves malformed key names rather than dropping them.
        let mixed = json!({
            "schedules": {
                "good": {
                    "name": "good",
                    "spec": {
                        "schedule": { "every": { "period": 60, "offset": 0 } },
                        "grace": 60,
                        "not_after": 60
                    },
                    "by": "owner",
                    "at": "20261206T120000Z"
                },
                "broken": {
                    "name": "broken",
                    "spec": {
                        "schedule": { "every": { "period": 1, "offset": 0 } },
                        "grace": 60,
                        "not_after": 60
                    },
                    "by": "owner",
                    "at": "20261206T120000Z"
                }
            }
        });
        let snap = snapshot_from_rules(&mixed).unwrap();
        assert_eq!(snap.valid.len(), 1);
        assert_eq!(snap.valid[0].name.as_str(), "good");
        assert!(snap.malformed.contains(&TimerName::new("broken").unwrap()));
    }
}
