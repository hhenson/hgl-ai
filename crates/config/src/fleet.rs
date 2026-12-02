//! Fleet policy a headless controller reads each turn (OWN-7, docs/owner.md §5): `[fleet]`.
//! Reviewer pools, family rules and the worker pool stay under `[github]`; the tick cadence
//! is `[console] status_every`. This section holds only what has no other home.

use std::collections::BTreeMap;

use std::fmt::Write as _;

use hgl_ai_proto::redact::single_line;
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
    /// Phased programmes the tick advances, phase by phase.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub track: Vec<Track>,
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
            track: Vec::new(),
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
        for t in &self.track {
            if !issue_ok(&t.issue)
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

/// Upper bound of the rendered fleet policy.
pub const MAX_POLICY: usize = 8 << 10;

/// The fleet policy a headless controller reads (OWN-7): `[fleet]`, the pools and gates of
/// `[github]` and the tick cadence of `[console]`. Owner-only actions and family rules are
/// whole; the rest is cut to [`MAX_POLICY`], work preferences last.
pub fn render(cfg: &crate::Config) -> String {
    let text = |t: &str| single_line(t.trim(), MAX_TEXT);
    let seats = |v: &[Seat]| {
        v.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let f = &cfg.fleet;
    // The owner-only actions and family rules come first and are never cut: `[fleet]`
    // validation bounds them well under MAX_POLICY.
    let mut head = String::from("Fleet policy (this host's configuration):\n");
    head.push_str("- Owner-only (escalate; never do):");
    for a in &f.owner_only {
        let _ = write!(head, " {};", text(a));
    }
    head.pop();
    head.push_str(
        ".\n- Family rules: a merge needs a clean receipt from a family other than the author's (ROLE-11)",
    );
    let names = |pick: &dyn Fn(&crate::RepoGate) -> bool| {
        cfg.github
            .gate
            .iter()
            .filter(|(_, g)| pick(g))
            .map(|(r, _)| text(r))
            .collect::<Vec<_>>()
    };
    let bar = names(&|g| g.owner_bar);
    if !bar.is_empty() {
        let _ = write!(
            head,
            "; owner bar, also excluding the signing architect's family: {}",
            bar.join(", ")
        );
    }
    let open = names(&|g| !g.review_receipt);
    if !open.is_empty() {
        let _ = write!(head, "; no receipt required: {}", open.join(", "));
    }
    if !cfg.github.spec_repos.is_empty() {
        let spec: Vec<_> = cfg.github.spec_repos.iter().map(|r| text(r)).collect();
        let _ = write!(head, "; routed by hand: {}", spec.join(", "));
    }
    head.push_str(".\n");
    let mut s = String::new();
    let tick = cfg.console.as_ref().map_or_else(
        || "the console's `status_every`".to_string(),
        |c| format!("every {} (`[console] status_every`)", text(&c.status_every)),
    );
    let post = f.status_post_every.as_deref().map_or_else(
        || "at every tick".to_string(),
        |p| format!("every {}", text(p)),
    );
    let _ = writeln!(s, "- Ticks: {tick}; status post {post}.");
    if f.open_prs.is_empty() {
        s.push_str("- Open-PR caps: none configured.\n");
    } else {
        let caps: Vec<_> = f
            .open_prs
            .iter()
            .map(|(r, n)| format!("{} {n}", text(r)))
            .collect();
        let _ = writeln!(
            s,
            "- Open-PR caps: {}; other repositories uncapped.",
            caps.join(", ")
        );
    }
    let pool = &cfg.github.implementor_pool;
    if pool.seats.is_empty() {
        s.push_str("- Worker pool: none; `pick-worker` names no seat.\n");
    } else {
        let _ = write!(
            s,
            "- Worker pool: {}; free below {} active tasks",
            seats(&pool.seats),
            pool.max_active
        );
        if !pool.exclude.is_empty() {
            let _ = write!(s, "; excluded {}", seats(&pool.exclude));
        }
        s.push_str(".\n");
    }
    if cfg.github.review_pools.is_empty() {
        s.push_str("- Reviewer pools: none; route every review by hand.\n");
    } else {
        s.push_str("- Reviewer pools:\n");
        for (repo, p) in &cfg.github.review_pools {
            let mut parts = Vec::new();
            for (name, v) in [
                ("tier1", &p.tier1),
                ("tier2", &p.tier2),
                ("tier3", &p.tier3),
            ] {
                if let Some(v) = v {
                    parts.push(format!("{name} {}", seats(v)));
                }
            }
            if !p.seats.is_empty() {
                parts.push(format!("fallback {}", seats(&p.seats)));
            }
            if p.manual {
                parts.push("manual".into());
            }
            let _ = writeln!(s, "  - {}: {}", text(repo), parts.join("; "));
        }
    }
    if !f.track.is_empty() {
        s.push_str("- Tracked programmes (tick step 8):");
        for t in &f.track {
            let _ = write!(s, " {}", text(&t.issue));
            if let Some(n) = t.through {
                let _ = write!(s, " through phase {n}");
            }
            if let Some(n) = &t.note {
                let _ = write!(s, " ({})", text(n));
            }
            s.push(';');
        }
        s.pop();
        s.push_str(".\n");
    }
    // Preferences last: only their tail can be cut.
    if f.prefer.is_empty() {
        s.push_str("- Work preferences: none; use the worker pool order.\n");
    } else {
        s.push_str("- Work preferences (first matching row):\n");
        for p in &f.prefer {
            let mut when = Vec::new();
            when.push(p.class.map_or("any class".into(), |c| format!("class {c}")));
            if let Some(w) = &p.work {
                when.push(format!("work {}", text(w)));
            }
            if let Some(h) = &p.hours {
                when.push(format!("{} {}", text(h), cfg.owner.timezone.name()));
            }
            let _ = write!(s, "  - {}:", when.join(", "));
            if !p.seats.is_empty() {
                let _ = write!(s, " seats {};", seats(&p.seats));
            }
            if !p.models.is_empty() {
                let models: Vec<_> = p.models.iter().map(|m| text(m)).collect();
                let _ = write!(s, " models {};", models.join(", "));
            }
            s.pop();
            if let Some(n) = &p.note {
                let _ = write!(s, " ({})", text(n));
            }
            s.push('\n');
        }
    }
    let room = MAX_POLICY.saturating_sub(head.len());
    head.push_str(&truncate(&s, room));
    head
}

/// `body` cut to at most `max` bytes on a character boundary, marked when cut.
fn truncate(body: &str, max: usize) -> String {
    if body.len() <= max {
        return body.to_string();
    }
    let mut end = max;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[... truncated by the bridge: {} of {} bytes shown]",
        &body[..end],
        end,
        body.len()
    )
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
             models = [\"m-light\"]\nhours = \"22:00-06:00\"\nnote = \"off-peak metered\"\n\
             [[fleet.track]]\nissue = \"demo#7\"\nthrough = 6\n",
        )
        .unwrap();
        assert_eq!(c.fleet.open_prs["demo"], 4);
        assert_eq!(c.fleet.track[0].through, Some(6));
        assert_eq!(c.fleet.prefer[0].class, Some(TaskClass::Simple));
        assert_eq!(parse_hours("22:00-06:00"), Some((1320, 360)));
        let back: Config = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        assert_eq!(back.fleet, c.fleet);
    }

    #[test]
    fn the_hgl_fleet_example_is_valid() {
        let c = parse(include_str!("../../../examples/hgl-fleet.toml")).unwrap();
        assert_eq!(c.fleet.open_prs["hgl-ai"], 4);
        assert_eq!(c.fleet.track[0].issue, "hgl-ai#728");
        assert_eq!(c.fleet.track[0].through, Some(6));
        assert_eq!(c.fleet.prefer[0].class, Some(TaskClass::Simple));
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
}
