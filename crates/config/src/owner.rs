use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Owner {
    pub timezone: OwnerTimeZone,
}

impl Owner {
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The IANA zone used to display UTC instants to the owner.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OwnerTimeZone(Tz);

impl OwnerTimeZone {
    pub fn name(self) -> &'static str {
        self.0.name()
    }

    pub fn date(self, at: DateTime<Utc>) -> NaiveDate {
        at.with_timezone(&self.0).date_naive()
    }

    pub fn format(self, at: DateTime<Utc>) -> String {
        if self.0 == Tz::UTC {
            return at.format("%Y-%m-%d %H:%M UTC").to_string();
        }
        at.with_timezone(&self.0)
            .format("%Y-%m-%d %H:%M %:z")
            .to_string()
    }

    /// Render a compact UTC stamp and leave legacy text as written.
    pub fn stamp(self, stamp: &str) -> String {
        hgl_ai_proto::parse_stamp(stamp)
            .map(|at| self.format(at))
            .unwrap_or_else(|| stamp.to_owned())
    }

    /// Localize only the leading stamp, preserving the rest of the line.
    pub fn line(self, line: &str) -> String {
        if let Some((stamp, rest)) = line.split_once(' ')
            && let Some(at) = hgl_ai_proto::parse_stamp(stamp)
        {
            return format!("{} {rest}", self.format(at));
        }
        line.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use crate::Config;

    #[test]
    fn owner_timezone_loads_and_formats_utc_instants() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let load = |owner| {
            std::fs::write(&path, format!("host = \"test\"\n{owner}")).unwrap();
            Config::load(&path)
        };
        let utc = load("").unwrap().owner.timezone;
        assert_eq!(utc.name(), "UTC");
        assert_eq!(utc.stamp("20261129T234000Z"), "2026-11-29 23:40 UTC");
        let cfg = load("[owner]\ntimezone = \"Asia/Dubai\"").unwrap();
        let dubai = cfg.owner.timezone;
        assert_eq!(dubai.name(), "Asia/Dubai");
        assert_eq!(dubai.stamp("20261129T234000Z"), "2026-11-30 03:40 +04:00");
        assert_eq!(
            dubai.line("20261129T234000Z controller:  checked"),
            "2026-11-30 03:40 +04:00 controller:  checked"
        );
        assert_eq!(dubai.line("legacy text"), "legacy text");
        cfg.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap().owner.timezone, dubai);
        let error = load("[owner]\ntimezone = \"Mars/Olympus\"").unwrap_err();
        assert!(error.to_string().contains("timezone"));
    }
}
