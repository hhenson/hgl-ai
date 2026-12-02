//! Fleet policy a headless controller reads each turn (OWN-7, docs/owner.md §5): `[fleet]`.
//! Reviewer pools, family rules and the worker pool stay under `[github]`; the tick cadence
//! is `[console] status_every`. This section holds only what has no other home.

use std::collections::BTreeMap;

use hgl_ai_proto::{Seat, TaskClass};
use serde::{Deserialize, Serialize};

/// Longest free-text value (a work kind, a note, an owner-only action), in bytes.
pub const MAX_TEXT: usize = 200;
/// Most preference rows and owner-only actions, so the rendered policy stays small.
pub const MAX_ROWS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Fleet {
    /// Most open pull requests per repository; a repository not listed has no cap.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub open_prs: BTreeMap<String, u32>,
    /// Seat and model preferences per work class, in order; the first matching row wins.
    #[serde(rename = "prefer", skip_serializing_if = "Vec::is_empty")]
    pub prefer: Vec<Preference>,
    /// Actions the controller escalates to the owner and never takes.
    #[serde(skip_serializing_if = "is_default_owner_only")]
    pub owner_only: Vec<String>,
    /// How often a tick turn posts a status report; absent: every tick.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_post_every: Option<String>,
}

impl Default for Fleet {
    fn default() -> Self {
        Self {
            open_prs: BTreeMap::new(),
            prefer: Vec::new(),
            owner_only: default_owner_only(),
            status_post_every: None,
        }
    }
}

/// One row of `[[fleet.prefer]]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Preference {
    /// The task class the row is for; absent: every class.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub class: Option<TaskClass>,
    /// The kind of work, as triage names it (free text); absent: every kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work: Option<String>,
    /// Seats in preference order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub seats: Vec<Seat>,
    /// Model slugs in preference order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// `HH:MM-HH:MM` in `[owner] timezone` when the row applies; it may wrap midnight.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hours: Option<String>,
    /// Why, for the controller (e.g. off-peak metered provider).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// The owner-only actions of OWN-7 when `owner_only` is not set.
pub fn default_owner_only() -> Vec<String> {
    [
        "specification and language rulings",
        "release tags",
        "force-merges of owner-authored pull requests (prepare the exact command)",
        "installs and credentials",
        "budget and mode changes",
        "deploys that need host sudo (the operator session's)",
    ]
    .map(String::from)
    .to_vec()
}

fn is_default_owner_only(v: &[String]) -> bool {
    v == default_owner_only()
}

fn text_ok(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= MAX_TEXT && !s.chars().any(char::is_control)
}

/// Minutes since midnight of `HH:MM`.
fn clock(s: &str) -> Option<u16> {
    let (h, m) = s.split_once(':')?;
    if h.len() != 2 || m.len() != 2 {
        return None;
    }
    let (h, m): (u16, u16) = (h.parse().ok()?, m.parse().ok()?);
    (h < 24 && m < 60).then_some(h * 60 + m)
}

/// Start and end, in minutes since midnight, of `HH:MM-HH:MM`; they differ.
pub fn parse_hours(s: &str) -> Option<(u16, u16)> {
    let (a, b) = s.split_once('-')?;
    let (a, b) = (clock(a)?, clock(b)?);
    (a != b).then_some((a, b))
}

impl Fleet {
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<(), String> {
        for repo in self.open_prs.keys() {
            if repo.is_empty() || repo.chars().any(|c| c.is_uppercase() || c == '/') {
                return Err(format!(
                    "fleet.open_prs: {repo:?}: use the bare, lower-case repository name"
                ));
            }
        }
        if self.prefer.len() > MAX_ROWS || self.owner_only.len() > MAX_ROWS {
            return Err(format!(
                "fleet: at most {MAX_ROWS} prefer rows and owner_only actions"
            ));
        }
        for (i, p) in self.prefer.iter().enumerate() {
            let row = i + 1;
            if p.seats.is_empty() && p.models.is_empty() {
                return Err(format!("fleet.prefer row {row}: name seats or models"));
            }
            for t in p.work.iter().chain(&p.note).chain(&p.models) {
                if !text_ok(t) {
                    return Err(format!(
                        "fleet.prefer row {row}: text must be one line of at most {MAX_TEXT} bytes"
                    ));
                }
            }
            if let Some(h) = &p.hours
                && parse_hours(h).is_none()
            {
                return Err(format!(
                    "fleet.prefer row {row}: hours {h:?}: use HH:MM-HH:MM"
                ));
            }
        }
        if let Some(a) = self.owner_only.iter().find(|a| !text_ok(a)) {
            return Err(format!(
                "fleet.owner_only: {a:?}: one line of at most {MAX_TEXT} bytes"
            ));
        }
        if let Some(s) = &self.status_post_every
            && !crate::parse_duration(s).is_some_and(|d| !d.is_zero())
        {
            return Err(format!("fleet.status_post_every {s:?}: use e.g. 3h"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    fn parse(extra: &str) -> Result<Config, String> {
        let c: Config =
            toml::from_str(&format!("host = \"h\"\n{extra}")).map_err(|e| e.to_string())?;
        c.validate().map_err(|e| e.to_string())?;
        Ok(c)
    }

    #[test]
    fn fleet_policy_round_trips_and_defaults_the_owner_only_list() {
        let c = parse("").unwrap();
        assert!(c.fleet.is_default());
        assert_eq!(c.fleet.owner_only, default_owner_only());
        let c = parse(
            "[fleet]\nstatus_post_every = \"3h\"\n[fleet.open_prs]\ndemo = 4\n\
             [[fleet.prefer]]\nclass = \"simple\"\nwork = \"docs\"\nseats = [\"w1\"]\n\
             models = [\"m-light\"]\nhours = \"22:00-06:00\"\nnote = \"off-peak metered\"\n",
        )
        .unwrap();
        assert_eq!(c.fleet.open_prs["demo"], 4);
        assert_eq!(c.fleet.prefer[0].class, Some(TaskClass::Simple));
        assert_eq!(parse_hours("22:00-06:00"), Some((1320, 360)));
        let back: Config = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        assert_eq!(back.fleet, c.fleet);
    }

    #[test]
    fn the_hgl_fleet_example_is_valid() {
        let c = parse(include_str!("../../../examples/hgl-fleet.toml")).unwrap();
        assert_eq!(c.fleet.open_prs["hgl-ai"], 4);
        assert_eq!(c.fleet.prefer[0].hours.as_deref(), Some("22:00-06:00"));
        assert_eq!(c.fleet.owner_only, default_owner_only());
    }

    #[test]
    fn fleet_policy_rejects_bad_values() {
        for bad in [
            "[fleet.open_prs]\nDemo = 1\n",
            "[fleet.open_prs]\n\"o/demo\" = 1\n",
            "[[fleet.prefer]]\nclass = \"simple\"\n",
            "[[fleet.prefer]]\nseats = [\"w1\"]\nhours = \"25:00-06:00\"\n",
            "[[fleet.prefer]]\nseats = [\"w1\"]\nhours = \"06:00-06:00\"\n",
            "[[fleet.prefer]]\nseats = [\"w1\"]\nnote = \"a\\nb\"\n",
            "[fleet]\nowner_only = [\"\"]\n",
            "[fleet]\nstatus_post_every = \"0s\"\n",
            "[fleet]\nunknown = 1\n",
        ] {
            assert!(parse(bad).is_err(), "accepted {bad:?}");
        }
        let long = "x".repeat(MAX_TEXT + 1);
        assert!(parse(&format!("[fleet]\nowner_only = [\"{long}\"]\n")).is_err());
    }
}
