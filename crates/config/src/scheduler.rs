//! Scheduler configuration (`[scheduler]`, `[[scheduler.schedules]]`, hgl-ai#1018).

use std::collections::BTreeSet;

use hgl_ai_proto::parse_stamp;
use hgl_ai_proto::timer::{
    Cron, DEFAULT_GRACE, DEFAULT_NOT_AFTER, DesiredSchedule, Schedule, ScheduleSource,
    ScheduleSpec, Secs, TimerName,
};
use serde::{Deserialize, Serialize};

use crate::{ConfigError, Result, parse_duration};

/// `[scheduler]` in `config.toml`: configured schedules owned by the scheduler service.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Scheduler {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub schedules: Vec<ScheduleEntry>,
}

impl Scheduler {
    pub fn is_default(&self) -> bool {
        self.schedules.is_empty()
    }

    pub fn validate(&self) -> Result<()> {
        let _ = self.desired_schedules()?;
        Ok(())
    }

    /// Validate and resolve every configured schedule into its protocol form.
    pub fn desired_schedules(&self) -> Result<Vec<DesiredSchedule>> {
        let mut seen = BTreeSet::new();
        let mut out = Vec::with_capacity(self.schedules.len());
        for entry in &self.schedules {
            let name = TimerName::new(&entry.name)
                .map_err(|e| ConfigError::Invalid(format!("scheduler.schedules: {e}")))?;
            if !seen.insert(name.clone()) {
                return Err(ConfigError::Invalid(format!(
                    "scheduler.schedules: duplicate schedule `{name}`"
                )));
            }
            let spec = entry.to_spec(&name)?;
            out.push(DesiredSchedule {
                name,
                source: ScheduleSource::Config,
                spec,
                registered_at: None,
            });
        }
        Ok(out)
    }
}

/// One `[[scheduler.schedules]]` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleEntry {
    pub name: String,
    /// Fixed interval (e.g. `"5m"`, `"1h"`). Mutually exclusive with `cron` and `at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every: Option<String>,
    /// Optional epoch offset for `every` (default `"0s"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<String>,
    /// Five-field cron expression (e.g. `"0 * * * *"`). Mutually exclusive with `every` and `at`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    /// IANA time zone for `cron` (default `"UTC"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tz: Option<String>,
    /// One-shot UTC stamp (`YYYYMMDDTHHMMSSZ`). Mutually exclusive with `every` and `cron`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// Maximum catch-up lateness (default `"5m"`; `"0s"` disables late catch-up).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grace: Option<String>,
    /// Tick freshness window (`not_after = fired_at + this`; default `"5m"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_after: Option<String>,
}

impl ScheduleEntry {
    fn to_spec(&self, name: &TimerName) -> Result<ScheduleSpec> {
        let forms = usize::from(self.every.is_some())
            + usize::from(self.cron.is_some())
            + usize::from(self.at.is_some());
        if forms != 1 {
            return Err(ConfigError::Invalid(format!(
                "scheduler.schedules.{name}: set exactly one of `every`, `cron` or `at`"
            )));
        }
        if self.offset.is_some() && self.every.is_none() {
            return Err(ConfigError::Invalid(format!(
                "scheduler.schedules.{name}: `offset` is only valid with `every`"
            )));
        }
        if self.tz.is_some() && self.cron.is_none() {
            return Err(ConfigError::Invalid(format!(
                "scheduler.schedules.{name}: `tz` is only valid with `cron`"
            )));
        }
        let schedule = if let Some(every) = &self.every {
            let period = parse_secs(every, &format!("scheduler.schedules.{name}.every"))?;
            let offset = match &self.offset {
                Some(o) => parse_secs(o, &format!("scheduler.schedules.{name}.offset"))?,
                None => 0,
            };
            Schedule::Every { period, offset }
        } else if let Some(expr) = &self.cron {
            let tz = self.tz.as_deref().unwrap_or("UTC");
            let cron = Cron::new(expr, tz).map_err(|e| {
                ConfigError::Invalid(format!("scheduler.schedules.{name}.cron: {e}"))
            })?;
            Schedule::Cron(cron)
        } else if let Some(at) = &self.at {
            let dt = parse_stamp(at).ok_or_else(|| {
                ConfigError::Invalid(format!(
                    "scheduler.schedules.{name}.at: expected YYYYMMDDTHHMMSSZ"
                ))
            })?;
            Schedule::At { at: dt.timestamp() }
        } else {
            unreachable!()
        };
        let grace = match &self.grace {
            Some(g) => parse_secs(g, &format!("scheduler.schedules.{name}.grace"))?,
            None => DEFAULT_GRACE,
        };
        let not_after = match &self.not_after {
            Some(n) => parse_secs(n, &format!("scheduler.schedules.{name}.not_after"))?,
            None => DEFAULT_NOT_AFTER,
        };
        let spec = ScheduleSpec {
            schedule,
            not_after,
            grace,
        };
        spec.check()
            .map_err(|e| ConfigError::Invalid(format!("scheduler.schedules.{name}: {e}")))?;
        Ok(spec)
    }
}

fn parse_secs(raw: &str, field: &str) -> Result<Secs> {
    let d = parse_duration(raw)
        .ok_or_else(|| ConfigError::Invalid(format!("{field}: invalid duration {raw:?}")))?;
    Secs::try_from(d.as_secs())
        .map_err(|_| ConfigError::Invalid(format!("{field}: duration out of range")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    #[test]
    fn config_parses_and_validates_scheduler_schedules() {
        let text = r#"
host = "hub-1"

[[scheduler.schedules]]
name = "watch"
every = "5m"
grace = "1m"
not_after = "2m"

[[scheduler.schedules]]
name = "digest"
cron = "0 * * * *"
tz = "UTC"

[[scheduler.schedules]]
name = "once"
at = "20261207T120000Z"
grace = "0s"
"#;
        let cfg: Config = toml::from_str(text).unwrap();
        cfg.validate().unwrap();
        let desired = cfg.scheduler.desired_schedules().unwrap();
        assert_eq!(desired.len(), 3);
        assert_eq!(desired[0].name.as_str(), "watch");
        assert_eq!(desired[0].source, ScheduleSource::Config);
        assert_eq!(desired[0].spec.grace, 60);
        assert_eq!(desired[0].spec.not_after, 120);
        assert_eq!(desired[1].name.as_str(), "digest");
        assert_eq!(desired[2].name.as_str(), "once");
        assert_eq!(desired[2].spec.grace, 0);
    }

    #[test]
    fn rejects_invalid_scheduler_entries() {
        for bad in [
            // Missing schedule form
            "host = \"h\"\n[[scheduler.schedules]]\nname = \"a\"\n",
            // Two schedule forms
            "host = \"h\"\n[[scheduler.schedules]]\nname = \"a\"\nevery = \"1m\"\ncron = \"* * * * *\"\n",
            // Period below MIN_PERIOD
            "host = \"h\"\n[[scheduler.schedules]]\nname = \"a\"\nevery = \"5s\"\n",
            // Duplicate names
            "host = \"h\"\n[[scheduler.schedules]]\nname = \"a\"\nevery = \"1m\"\n[[scheduler.schedules]]\nname = \"a\"\nevery = \"2m\"\n",
            // tz on every
            "host = \"h\"\n[[scheduler.schedules]]\nname = \"a\"\nevery = \"1m\"\ntz = \"UTC\"\n",
            // offset on cron
            "host = \"h\"\n[[scheduler.schedules]]\nname = \"a\"\ncron = \"0 * * * *\"\noffset = \"10s\"\n",
            // Bad cron timezone
            "host = \"h\"\n[[scheduler.schedules]]\nname = \"a\"\ncron = \"0 * * * *\"\ntz = \"No/Zone\"\n",
            // Zero not_after
            "host = \"h\"\n[[scheduler.schedules]]\nname = \"a\"\nevery = \"1m\"\nnot_after = \"0s\"\n",
        ] {
            let cfg: Config = toml::from_str(bad).unwrap();
            assert!(cfg.validate().is_err(), "{bad}");
        }
    }
}
