//! The controller's runbook and fleet policy as one versioned document in `HGL_STATE`
//! (OWN-7, hgl-ai#721). `controller.runbook` holds the current revision;
//! `controller.runbook.r<N>` keeps every revision unchanged, the history the console shows.

use serde::{Deserialize, Serialize};

/// The key of the current revision.
pub const KEY: &str = "controller.runbook";
/// Longest document text: it goes whole into every headless controller prompt.
pub const MAX_TEXT: usize = 32 << 10;
/// Longest author, source and reason.
pub const MAX_FIELD: usize = 512;

/// The key of revision `n`'s history entry.
pub fn revision_key(n: u64) -> String {
    format!("{KEY}.r{n}")
}

/// The revision a history key names, if it is one.
pub fn key_revision(key: &str) -> Option<u64> {
    let n = key.strip_prefix(KEY)?.strip_prefix(".r")?;
    (!n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit()))
        .then(|| n.parse().ok())
        .flatten()
        .filter(|&n| n > 0)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Runbook {
    pub v: u32,
    /// 1, 2, 3, …; one more than the revision it replaced.
    pub revision: u64,
    /// The publishing seat or handle.
    pub author: String,
    /// UTC stamp of the publish (`YYYYMMDDTHHMMSSZ`).
    pub date: String,
    /// Where the text came from, e.g. `hgl-ai@<sha> skill/controller-runbook.md`.
    pub source: String,
    pub reason: String,
    /// The runbook and the fleet policy, Markdown.
    pub text: String,
    /// The periodic status cadence in seconds (`[fleet] status_post_every`); absent: a
    /// periodic report every tick. The bridge turns it into each tick's interval.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_post_secs: Option<u64>,
}

/// The first line of the periodic status report for `interval` (tick step 7).
pub fn periodic_heading(interval: &str) -> String {
    format!("Periodic status for {interval}")
}

/// Whether a status report `body` is the periodic report for `interval`: its first line.
pub fn is_periodic_for(body: &str, interval: &str) -> bool {
    body.lines()
        .next()
        .is_some_and(|l| l.trim() == periodic_heading(interval))
}

/// The periodic status interval a tick at `at` serves: `at` rounded down to a multiple
/// of `cadence` seconds since the epoch, or `at` itself without a cadence (tick step 7).
pub fn periodic_interval(at: chrono::DateTime<chrono::Utc>, cadence: Option<u64>) -> String {
    let t = at.timestamp();
    let start = match cadence {
        Some(c) if c > 0 => t - t.rem_euclid(c as i64),
        _ => t,
    };
    chrono::DateTime::from_timestamp(start, 0)
        .map_or_else(|| crate::utc_stamp(at), crate::utc_stamp)
}

impl Runbook {
    pub fn validate(&self) -> Result<(), String> {
        if self.v != 1 {
            return Err(format!("runbook: unknown version {}", self.v));
        }
        if self.revision == 0 {
            return Err("runbook: revision starts at 1".into());
        }
        crate::check_stamp(&self.date).map_err(|_| "runbook: date is not a UTC stamp")?;
        for (name, value) in [
            ("author", &self.author),
            ("source", &self.source),
            ("reason", &self.reason),
        ] {
            if value.trim().is_empty()
                || value.len() > MAX_FIELD
                || value.chars().any(char::is_control)
            {
                return Err(format!(
                    "runbook: {name} must be one line of 1 to {MAX_FIELD} bytes"
                ));
            }
        }
        if self.status_post_secs == Some(0) {
            return Err("runbook: status_post_secs must be positive".into());
        }
        if self.text.trim().is_empty() || self.text.len() > MAX_TEXT {
            return Err(format!("runbook: text must be 1 to {MAX_TEXT} bytes"));
        }
        if self
            .text
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t')
        {
            return Err("runbook: text has control characters".into());
        }
        Ok(())
    }

    /// Parse and validate a stored value.
    pub fn parse(value: &str) -> Result<Self, String> {
        let r: Self = serde_json::from_str(value).map_err(|e| format!("runbook: {e}"))?;
        r.validate()?;
        Ok(r)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("a runbook serializes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc() -> Runbook {
        Runbook {
            v: 1,
            revision: 3,
            author: "controller".into(),
            date: "20261202T140000Z".into(),
            source: "hgl-ai@0123abcd skill/controller-runbook.md".into(),
            reason: "add phase tracking".into(),
            text: "# Runbook\n\n- tick: …\n".into(),
            status_post_secs: Some(3 * 3600),
        }
    }

    #[test]
    fn a_runbook_round_trips_and_rejects_bad_fields() {
        let d = doc();
        assert_eq!(Runbook::parse(&d.to_json()).unwrap(), d);
        let bad: [fn(&mut Runbook); 9] = [
            |d| d.status_post_secs = Some(0),
            |d| d.v = 2,
            |d| d.revision = 0,
            |d| d.date = "2026-12-02".into(),
            |d| d.author = String::new(),
            |d| d.reason = "a\nb".into(),
            |d| d.source = "s".repeat(MAX_FIELD + 1),
            |d| d.text = "x".repeat(MAX_TEXT + 1),
            |d| d.text = "bell \u{7}".into(),
        ];
        for f in bad {
            let mut d = doc();
            f(&mut d);
            assert!(Runbook::parse(&d.to_json()).is_err(), "{d:?}");
        }
        assert!(Runbook::parse(r#"{"v":1}"#).is_err());
        let mut extra: serde_json::Value = serde_json::from_str(&doc().to_json()).unwrap();
        extra["extra"] = 1.into();
        assert!(Runbook::parse(&extra.to_string()).is_err());
    }

    #[test]
    fn a_tick_serves_the_interval_its_time_rounds_down_to() {
        use chrono::TimeZone;
        let at = |h, m| chrono::Utc.with_ymd_and_hms(2026, 12, 2, h, m, 0).unwrap();
        let three = Some(3 * 3600);
        // Hourly ticks with a three-hour cadence: 00, 01 and 02 share one interval.
        for h in 0..3 {
            assert_eq!(periodic_interval(at(h, 0), three), "20261202T000000Z");
        }
        assert_eq!(periodic_interval(at(3, 0), three), "20261202T030000Z");
        assert_eq!(periodic_interval(at(5, 59), three), "20261202T030000Z");
        // Without a cadence every tick is its own interval.
        assert_eq!(periodic_interval(at(1, 0), None), "20261202T010000Z");
        // An old document without the field still parses.
        let mut v: serde_json::Value = serde_json::from_str(&doc().to_json()).unwrap();
        v.as_object_mut().unwrap().remove("status_post_secs");
        assert_eq!(
            Runbook::parse(&v.to_string()).unwrap().status_post_secs,
            None
        );
    }

    #[test]
    fn only_the_first_line_marks_a_periodic_report() {
        let i = "20261202T030000Z";
        assert!(is_periodic_for(
            "Periodic status for 20261202T030000Z\n## Landed",
            i
        ));
        assert!(is_periodic_for(
            "  Periodic status for 20261202T030000Z  ",
            i
        ));
        assert!(!is_periodic_for(
            "## Landed\nPeriodic status for 20261202T030000Z",
            i
        ));
        assert!(!is_periodic_for("Periodic status for 20261202T000000Z", i));
        assert!(!is_periodic_for("", i));
    }

    #[test]
    fn history_keys_name_their_revision() {
        assert_eq!(revision_key(7), "controller.runbook.r7");
        assert_eq!(key_revision("controller.runbook.r7"), Some(7));
        for bad in [
            "controller.runbook",
            "controller.runbook.r",
            "controller.runbook.r0",
            "controller.runbook.r07",
            "controller.runbook.rx",
            "controller.runbookr7",
        ] {
            assert_eq!(key_revision(bad), None, "{bad}");
        }
    }
}
