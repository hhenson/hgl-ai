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
        }
    }

    #[test]
    fn a_runbook_round_trips_and_rejects_bad_fields() {
        let d = doc();
        assert_eq!(Runbook::parse(&d.to_json()).unwrap(), d);
        let bad: [fn(&mut Runbook); 8] = [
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
