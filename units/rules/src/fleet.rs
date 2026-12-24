use std::collections::{BTreeMap, BTreeSet};

use crate::Seat;
type TaskClass = String;
use serde::{Deserialize, Serialize};

/// Longest free-text value (a work kind, a note, an owner-only action, a seat
/// quality), in bytes.
pub const MAX_TEXT: usize = 200;
/// Most preference rows, owner-only actions and seat qualities, so the rendered
/// policy stays small.
pub const MAX_ROWS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Fleet {
    /// Additional watched repositories to build on the nightly tick.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub nightly_repos: BTreeSet<String>,
    /// Worker slots through landing per repository. Unlisted repositories have no cap.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub open_prs: BTreeMap<String, u32>,
    /// Coordinator authorization for new feature assignments. Default paused.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub feature_intake: bool,
    /// Minutes of continuous spare intake capacity before each alert.
    pub idle_intake_minutes: std::num::NonZeroU32,
    /// Optional repository-specific subset of the implementor pool for intake alerts.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub intake_seats: BTreeMap<String, BTreeSet<Seat>>,
    /// Seat and model preferences per work class, in order; the first matching row wins.
    #[serde(rename = "prefer", skip_serializing_if = "Vec::is_empty")]
    pub prefer: Vec<Preference>,
    /// Phased programmes the tick advances, phase by phase.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub track: Vec<Track>,
    /// Actions the controller escalates to the owner and never takes.
    #[serde(skip_serializing_if = "is_default_owner_only")]
    pub owner_only: Vec<String>,
    /// How often a tick turn posts a status report; absent: every tick.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_post_every: Option<String>,
    /// Expected bridge hosts and their seats for the fleet health check.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub bridge_hosts: BTreeMap<String, BTreeSet<Seat>>,
    /// Use pinned recipe thresholds for scheduled foreground-build alerts
    /// after a retention-capable coordinator is available for rollback.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub foreground_recipe_alerts: bool,
    /// Documented operational reasons for currently planned builder drains.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub builder_drains: BTreeMap<String, String>,
    /// Minutes an assigned seat holding an open owner-priority task may stay without a turn
    /// before fleet health reports it (hgl-ai#1467).
    pub priority_idle_minutes: std::num::NonZeroU32,
}

impl Default for Fleet {
    fn default() -> Self {
        Self {
            nightly_repos: BTreeSet::new(),
            open_prs: BTreeMap::new(),
            feature_intake: false,
            idle_intake_minutes: std::num::NonZeroU32::new(30).unwrap(),
            intake_seats: BTreeMap::new(),
            prefer: Vec::new(),
            track: Vec::new(),
            owner_only: default_owner_only(),
            status_post_every: None,
            bridge_hosts: BTreeMap::new(),
            foreground_recipe_alerts: false,
            builder_drains: BTreeMap::new(),
            priority_idle_minutes: std::num::NonZeroU32::new(30).unwrap(),
        }
    }
}

/// One row of `[[fleet.prefer]]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Preference {
    /// Obsolete preference retained for config check. Never authorizes an exception.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub outside_cap: bool,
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

/// One row of `[[fleet.track]]`: a parent issue whose phases the tick moves forward.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Track {
    /// The parent issue, `repo#N`.
    pub issue: String,
    /// The last phase to track; absent: every phase the issue lists.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub through: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

fn issue_ok(s: &str) -> bool {
    s.split_once('#').is_some_and(|(repo, n)| {
        !repo.is_empty()
            && repo
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
            && !n.starts_with('0')
            && !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_digit())
    })
}

/// The owner-only actions of OWN-7 when `owner_only` is not set. The controller's prompt
/// has them as they are, so those on releases hold whether or not unit release serves a
/// repository yet.
pub fn default_owner_only() -> Vec<String> {
    [
        "specification and language rulings",
        "a release tag of a repository that unit release does not serve",
        "the yes to a release by unit release, only for `approval = \"owner\"` and \
         `override publish` (any other goes out without a question once every proof is there)",
        "registering and requesting owner-authored merges through the sole lander",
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
    pub fn validate(&self) -> Result<(), String> {
        for repo in &self.nightly_repos {
            crate::check_repo(repo).map_err(|e| format!("fleet.nightly_repos: {e}"))?;
            if repo.contains("..") || repo.ends_with('.') || repo != &repo.to_ascii_lowercase() {
                return Err("fleet.nightly_repos needs lowercase repository names with no empty key components".into());
            }
        }
        for (host, seats) in &self.bridge_hosts {
            crate::dispatch_hold::check_host(host)
                .map_err(|e| format!("fleet.bridge_hosts: {e}"))?;
            if seats.is_empty() {
                return Err(format!(
                    "fleet.bridge_hosts: {host} needs at least one seat"
                ));
            }
        }
        for (builder, reason) in &self.builder_drains {
            crate::builder_inbox(builder).map_err(|e| format!("fleet.builder_drains: {e}"))?;
            if !text_ok(reason) {
                return Err(format!(
                    "fleet.builder_drains: {builder} needs a one-line reason of at most {MAX_TEXT} bytes"
                ));
            }
        }
        for repo in self.open_prs.keys() {
            if repo.is_empty() || repo.chars().any(|c| c.is_uppercase() || c == '/') {
                return Err(format!(
                    "fleet.open_prs: {repo:?}: use the bare, lower-case repository name"
                ));
            }
        }
        if let Some(repo) = self
            .intake_seats
            .keys()
            .find(|repo| !self.open_prs.contains_key(*repo))
        {
            return Err(format!(
                "fleet.intake_seats.{repo}: configure an open_prs cap for this repository"
            ));
        }
        if self.open_prs.len() > MAX_CAPS || self.track.len() > MAX_TRACK {
            return Err(format!(
                "fleet: at most {MAX_CAPS} open_prs caps and {MAX_TRACK} tracked programmes"
            ));
        }
        for t in &self.track {
            if !issue_ok(&t.issue)
                || t.issue.len() > MAX_ISSUE
                || t.through == Some(0)
                || t.note.as_deref().is_some_and(|n| !text_ok(n))
            {
                return Err(format!(
                    "fleet.track {:?}: use issue = \"repo#N\", through >= 1, a one-line note",
                    t.issue
                ));
            }
        }
        if self.prefer.len() > MAX_ROWS
            || self.owner_only.len() > MAX_ROWS
            || self.track.len() > MAX_ROWS
        {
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
        if self.owner_only.iter().map(|a| a.len() + 2).sum::<usize>() > MAX_OWNER_ONLY {
            return Err(format!(
                "fleet.owner_only: at most {MAX_OWNER_ONLY} bytes in all"
            ));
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
pub const MAX_OWNER_ONLY: usize = 2 << 10;
pub const MAX_TRACK: usize = 8;
pub const MAX_ISSUE: usize = 100;
pub const MAX_CAPS: usize = 64;
#[cfg(test)]
mod tests {
    use super::*;
    #[derive(Serialize, Deserialize)]
    struct Config {
        #[serde(default)]
        fleet: Fleet,
    }
    fn parse(s: &str) -> Result<Config, String> {
        let c: Config = toml::from_str(s).map_err(|e| e.to_string())?;
        c.fleet.validate()?;
        Ok(c)
    }
    #[test]

    fn fleet_policy_round_trips_and_defaults_the_owner_only_list() {
        let c = parse("").unwrap();
        assert_eq!(c.fleet, Fleet::default());
        assert!(!c.fleet.feature_intake);
        assert_eq!(c.fleet.owner_only, default_owner_only());
        let c = parse(
            "[fleet]\nfeature_intake = true\nstatus_post_every = \"3h\"\n[fleet.open_prs]\ndemo = 4\n\
             [[fleet.prefer]]\nclass = \"simple\"\nwork = \"docs\"\nseats = [\"w1\"]\n\
             models = [\"m-light\"]\nhours = \"22:00-06:00\"\nnote = \"off-peak metered\"\n\
             [[fleet.track]]\nissue = \"demo#7\"\nthrough = 6\n",
        )
        .unwrap();
        assert!(c.fleet.feature_intake);
        assert_eq!(c.fleet.open_prs["demo"], 4);
        assert_eq!(c.fleet.track[0].through, Some(6));
        assert_eq!(c.fleet.prefer[0].class, Some("simple".into()));
        assert_eq!(parse_hours("22:00-06:00"), Some((1320, 360)));
        let back: Config = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        assert_eq!(back.fleet, c.fleet);
    }
    /// Unit release asks for the owner's yes in two cases only (hgl-ai#4509).
    #[test]
    fn default_owner_only_leaves_a_proven_release_to_unit_release() {
        let fleet = Fleet::default();
        fleet.validate().unwrap();
        let releases: Vec<_> = fleet
            .owner_only
            .iter()
            .filter(|a| a.contains("release"))
            .collect();
        assert_eq!(
            releases,
            [
                "a release tag of a repository that unit release does not serve",
                "the yes to a release by unit release, only for `approval = \"owner\"` and \
                 `override publish` (any other goes out without a question once every proof \
                 is there)",
            ]
        );
    }
    #[test]
    fn fleet_policy_rejects_bad_values() {
        for bad in [
            "[fleet]\nnightly_repos = ['owner/repo']",
            "[fleet]\nnightly_repos = ['one..two']",
            "[fleet.open_prs]\nDemo = 1\n",
            "[fleet.open_prs]\n\"o/demo\" = 1\n",
            "[[fleet.prefer]]\nclass = \"simple\"\n",
            "[[fleet.prefer]]\nseats = [\"w1\"]\nhours = \"25:00-06:00\"\n",
            "[[fleet.prefer]]\nseats = [\"w1\"]\nhours = \"06:00-06:00\"\n",
            "[[fleet.prefer]]\nseats = [\"w1\"]\nnote = \"a\\nb\"\n",
            "[fleet]\nowner_only = [\"\"]\n",
            &format!(
                "[fleet]\nowner_only = [{}]\n",
                vec![format!("\"{}\"", "a".repeat(150)); 14].join(", ")
            ),
            "[fleet]\nstatus_post_every = \"0s\"\n",
            "[fleet]\nunknown = 1\n",
            "[[fleet.track]]\nissue = \"demo\"\n",
            "[[fleet.track]]\nissue = \"demo#07\"\n",
            "[[fleet.track]]\nissue = \"Demo#7\"\n",
            "[[fleet.track]]\nissue = \"demo#7\"\nthrough = 0\n",
        ] {
            assert!(parse(bad).is_err(), "accepted {bad:?}");
        }
        let long = "x".repeat(MAX_TEXT + 1);
        assert!(parse(&format!("[fleet]\nowner_only = [\"{long}\"]\n")).is_err());
    }
    #[test]
    fn tracked_programmes_survive_the_most_caps_and_preferences_allowed() {
        let mut c = parse("[[fleet.track]]\nissue = \"demo#7\"\nthrough = 6\nnote = \"console\"\n")
            .unwrap();
        c.fleet.open_prs = (0..MAX_CAPS)
            .map(|i| (format!("repo-{i:03}-{}", "x".repeat(60)), 4))
            .collect();
        c.fleet.prefer = vec![
            Preference {
                work: Some("w".repeat(150)),
                note: Some("n".repeat(150)),
                seats: vec![Seat::new("w1").unwrap()],
                ..Default::default()
            };
            MAX_ROWS
        ];
        c.fleet.validate().unwrap();
        let back: Fleet = serde_json::from_value(serde_json::json!(c.fleet)).unwrap();
        assert_eq!(back.track, c.fleet.track);
        let mut too_many = c.fleet.clone();
        too_many.open_prs.insert("one-more".into(), 1);
        assert!(too_many.validate().is_err());
        let mut long = c.fleet.clone();
        long.track[0].issue = format!("{}#7", "r".repeat(MAX_ISSUE));
        assert!(long.validate().is_err());
    }
}
