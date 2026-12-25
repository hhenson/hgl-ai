//! `[cap]`: when `hgl-ai cap` starts a command (Linux, hgl-ai#3051, docs/roles.md ROLE-17).

use serde::{Deserialize, Serialize};

use crate::parse_duration;

/// A waiting cap reads these again at each check, so a change needs no restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Cap {
    /// GiB all running caps of the host may hold together, each counted at
    /// `count_percent` of its size.
    pub total_gib: u32,
    pub count_percent: u32,
    /// GiB of memory that must be available when a cap starts, beside `start_percent` of
    /// its size.
    pub reserve_gib: u32,
    pub start_percent: u32,
    /// How long a waiting cap keeps later ones from starting; `0` lets any that fits start.
    pub block_for: String,
    /// Time between two checks of a waiting cap.
    pub recheck: String,
    /// How often a waiting cap says what it waits for.
    pub report_every: String,
    /// How long the last processes of an ended cap may take to exit before its slice is
    /// left to them.
    pub slice_wait: String,
}

impl Default for Cap {
    fn default() -> Self {
        Cap {
            total_gib: 400,
            count_percent: 40,
            reserve_gib: 20,
            start_percent: 25,
            block_for: "300s".into(),
            recheck: "2s".into(),
            report_every: "1m".into(),
            slice_wait: "1s".into(),
        }
    }
}

impl Cap {
    pub(crate) fn is_default(&self) -> bool {
        *self == Cap::default()
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.total_gib == 0 {
            return Err("cap.total_gib must be at least 1".into());
        }
        if !(1..=100).contains(&self.count_percent) {
            return Err(format!(
                "cap.count_percent {}: from 1 to 100",
                self.count_percent
            ));
        }
        if self.start_percent > 100 {
            return Err(format!(
                "cap.start_percent {}: at most 100",
                self.start_percent
            ));
        }
        for (key, text, zero) in [
            ("block_for", &self.block_for, true),
            ("recheck", &self.recheck, false),
            ("report_every", &self.report_every, false),
            ("slice_wait", &self.slice_wait, true),
        ] {
            if !parse_duration(text).is_some_and(|d| zero || !d.is_zero()) {
                let kind = if zero {
                    "duration"
                } else {
                    "positive duration"
                };
                return Err(format!("cap.{key} {text:?}: expected a {kind}"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::Config;

    fn set(line: &str) -> Config {
        let text = toml::to_string(&Config::new("h")).unwrap();
        assert!(!text.contains("[cap]"));
        toml::from_str(&format!("{text}\n[cap]\n{line}\n")).unwrap()
    }

    #[test]
    fn the_operators_defaults_hold_for_absent_keys() {
        let cap = set("total_gib = 300").cap;
        assert_eq!((cap.total_gib, cap.reserve_gib), (300, 20));
        assert_eq!((cap.start_percent, cap.block_for.as_str()), (25, "300s"));
        assert_eq!(
            (super::Cap::default().total_gib, cap.count_percent),
            (400, 40)
        );
    }

    #[test]
    fn bad_values_are_refused() {
        for good in [
            "block_for = \"0\"",
            "slice_wait = \"0s\"",
            "reserve_gib = 0",
        ] {
            set(good).validate().unwrap();
        }
        for (bad, key) in [
            ("total_gib = 0", "total_gib"),
            ("count_percent = 0", "count_percent"),
            ("count_percent = 101", "count_percent"),
            ("start_percent = 101", "start_percent"),
            ("block_for = \"soon\"", "block_for"),
            ("recheck = \"0s\"", "recheck"),
            ("report_every = \"0\"", "report_every"),
            ("slice_wait = \"1x\"", "slice_wait"),
        ] {
            let e = set(bad).validate().unwrap_err().to_string();
            assert!(e.contains(&format!("cap.{key}")), "{e}");
        }
    }
}
