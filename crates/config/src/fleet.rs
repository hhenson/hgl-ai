//! Fleet policy a headless controller reads each turn (OWN-7, docs/owner.md §5): `[fleet]`.
//! Reviewer pools, family rules and the worker pool stay under `[github]`; the tick cadence
//! is `[console] status_every`. This section holds only what has no other home.

use std::collections::{BTreeMap, BTreeSet};

use std::fmt::Write as _;

use hgl_ai_proto::redact::single_line;
use hgl_ai_proto::{Seat, TaskClass};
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
    /// Trusted public view of the hub user registry for separate service accounts.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_registry: Option<std::path::PathBuf>,
    /// Registered coordinator user allowed to publish as the configured coordinator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_coordinator_user: Option<String>,
    /// Registered seat user whose key authenticates the controller seat, in place of the
    /// user of the bridge that shares its host (hgl-ai#2917).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_controller_user: Option<String>,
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
            review_registry: None,
            review_coordinator_user: None,
            review_controller_user: None,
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

/// The owner-only actions of OWN-7 when `owner_only` is not set.
pub fn default_owner_only() -> Vec<String> {
    [
        "specification and language rulings",
        "release tags",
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
    pub(crate) fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn validate(&self) -> Result<(), String> {
        for repo in &self.nightly_repos {
            hgl_ai_proto::build::check_repo(repo)
                .map_err(|e| format!("fleet.nightly_repos: {e}"))?;
            if repo.contains("..") || repo.ends_with('.') || repo != &repo.to_ascii_lowercase() {
                return Err("fleet.nightly_repos needs lowercase repository names with no empty key components".into());
            }
        }
        for (host, seats) in &self.bridge_hosts {
            hgl_ai_proto::dispatch_hold::check_host(host)
                .map_err(|e| format!("fleet.bridge_hosts: {e}"))?;
            if seats.is_empty() {
                return Err(format!(
                    "fleet.bridge_hosts: {host} needs at least one seat"
                ));
            }
        }
        for (builder, reason) in &self.builder_drains {
            hgl_ai_proto::build::builder_inbox(builder)
                .map_err(|e| format!("fleet.builder_drains: {e}"))?;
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

/// Upper bound of the rendered fleet policy.
pub const MAX_POLICY: usize = 8 << 10;

/// Working repositories without an explicit review destination. A missing pool
/// still falls back to the controller, but config check should flag the omission.
pub fn missing_review_routes(cfg: &crate::Config) -> impl Iterator<Item = &str> {
    let g = &cfg.github;
    g.repos.iter().map(String::as_str).filter(|repo| {
        !crate::ReviewPool::hand_routed(repo, &g.spec_repos)
            && g.review_pools
                .get(*repo)
                .is_none_or(|p| !p.manual && p.all_seats().next().is_none())
    })
}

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
    let mut head = render_head(cfg);
    // `check_head` holds a valid configuration's head to MAX_HEAD; an unvalidated one is
    // still cut to the policy bound rather than overflow it.
    if head.len() > MAX_HEAD {
        head = truncate_within(&head, MAX_POLICY);
    }
    let mut s = String::new();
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
    s.push_str(
        "- Report held work and caps, owner PRs separately, actual landings this interval \
         and justified exceptions. For --over-cap and --second-task use \
         'landing general | current fault | concrete fix' or 'landing #N | current blocker | concrete fix'.\n",
    );
    let pool = &cfg.github.implementor_pool;
    if pool.seats.is_empty() {
        s.push_str("- Worker pool: none; `pick-worker` names no seat.\n");
    } else {
        let _ = write!(
            s,
            "- Worker pool: {}; free below {} active task{}",
            seats(&pool.seats),
            pool.max_active,
            if pool.max_active == 1 { "" } else { "s" }
        );
        if !pool.exclude.is_empty() {
            let _ = write!(s, "; excluded {}", seats(&pool.exclude));
        }
        s.push_str(".\n");
    }
    let manual = cfg
        .github
        .repos
        .iter()
        .filter(|repo| !cfg.github.routes_notes(repo))
        .map(|repo| text(repo))
        .collect::<Vec<_>>();
    if !manual.is_empty() {
        let _ = writeln!(
            s,
            "- Reviews by hand via {}: {}.",
            text(&cfg.github.controller),
            manual.join(", ")
        );
    }
    if cfg.github.review_pools.is_empty() {
        s.push_str("- Reviewer pools: none; route every review by hand.\n");
    } else {
        s.push_str("- Reviewer pools:\n");
        for (repo, p) in &cfg.github.review_pools {
            if !p.automatic(repo, &cfg.github.spec_repos) {
                continue;
            }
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
            let _ = writeln!(s, "  - {}: {}", text(repo), parts.join("; "));
        }
    }
    let notes: Vec<_> = f
        .track
        .iter()
        .filter_map(|t| {
            t.note
                .as_ref()
                .map(|n| format!("{}: {}", text(&t.issue), text(n)))
        })
        .collect();
    if !notes.is_empty() {
        let _ = writeln!(s, "- Tracked programme notes: {}.", notes.join("; "));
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
            if let Some(n) = &p.note
                && !n.trim().eq_ignore_ascii_case("outside the cap")
            {
                let _ = write!(s, " ({})", text(n));
            }
            s.push('\n');
        }
    }
    let room = MAX_POLICY.saturating_sub(head.len());
    head.push_str(&truncate_within(&s, room));
    head
}

/// The protected head of the policy, as rendered (escaped): cadence, owner-only actions,
/// family rules and tracked programmes. Never cut; [`check_head`] bounds it.
pub fn render_head(cfg: &crate::Config) -> String {
    let text = |t: &str| single_line(t.trim(), MAX_TEXT);
    let f = &cfg.fleet;
    // The cadence, owner-only actions and family rules come first and are never cut. Their
    // size is bounded on its own: owner_only by validation (MAX_OWNER_ONLY), each list of
    // repositories by MAX_LIST, so the head stays under MAX_HEAD whatever the gate map holds.
    let mut head = String::from("Fleet policy (this host's configuration):\n");
    let tick = cfg.console.as_ref().map_or_else(
        || "the console's `status_every`".to_string(),
        |c| format!("every {} (`[console] status_every`)", text(&c.status_every)),
    );
    let post = f.status_post_every.as_deref().map_or_else(
        || "at every tick".to_string(),
        |p| {
            format!(
                "every {} (tick step 7 decides from `hgl-ai status list`)",
                text(p)
            )
        },
    );
    let _ = writeln!(head, "- Ticks: {tick}; status post {post}.");
    head.push_str("- Owner-only (escalate; never do):");
    for a in &f.owner_only {
        let _ = write!(head, " {};", text(a));
    }
    head.pop();
    head.push_str(
        ".\n- ROLE-11 overrides conflicting preferences and notes, including on compiler PRs. \
         Preferences rank eligible seats only. Require a clean review at the current head. \
         GPT-only work needs independent AGY Neon first at each head, with Sol as fallback. \
         Require a later clean high-effort Astra final from another seat only for complex GPT-only \
         code with Sol as the sole valid reviewer at that head. Other work, including mixed-family \
         work, requires a reviewer outside every contributor family",
    );
    let names = |pick: &dyn Fn(&crate::RepoGate) -> bool| {
        capped(
            cfg.github
                .gate
                .iter()
                .filter(|(_, g)| pick(g))
                .map(|(r, _)| text(r)),
        )
    };
    let bar = names(&|g| g.owner_bar);
    if !bar.is_empty() {
        let _ = write!(
            head,
            "; owner bar, also excluding the signing architect's family: {bar}"
        );
    }
    let open = names(&|g| !g.review_receipt);
    if !open.is_empty() {
        let _ = write!(head, "; no receipt required: {open}");
    }
    if !cfg.github.spec_repos.is_empty() {
        let spec = capped(cfg.github.spec_repos.iter().map(|r| text(r)));
        let _ = write!(head, "; routed by hand: {spec}");
    }
    head.push_str(".\n");
    if !f.track.is_empty() {
        head.push_str("- Tracked programmes (tick step 8):");
        for t in &f.track {
            let _ = write!(head, " {}", text(&t.issue));
            if let Some(n) = t.through {
                let _ = write!(head, " through phase {n}");
            }
            head.push(';');
        }
        head.pop();
        head.push_str(".\n");
    }
    head
}

/// The rendered head fits [`MAX_HEAD`]: raw byte limits cannot see escaping (a decomposed
/// character renders several times longer), so the configuration is checked as rendered.
pub fn check_head(cfg: &crate::Config) -> Result<(), String> {
    let n = render_head(cfg).len();
    if n > MAX_HEAD {
        return Err(format!(
            "fleet: the protected policy (cadence, owner_only, family rules, tracked \
             programmes) renders to {n} bytes; the limit is {MAX_HEAD}"
        ));
    }
    Ok(())
}

const MARKER_MAX: usize = 96;

/// Longest rendered list of repositories in the protected head; the rest are counted.
pub const MAX_LIST: usize = 1 << 10;
/// Longest total of the owner-only actions.
pub const MAX_OWNER_ONLY: usize = 2 << 10;
/// Bound of the protected head: cadence, owner-only actions and three repository lists.
pub const MAX_HEAD: usize =
    512 + MAX_OWNER_ONLY + 64 + 3 * (MAX_LIST + 128) + 64 + MAX_TRACK * (MAX_ISSUE + 32);
/// Most tracked programmes, and the longest tracked issue reference.
pub const MAX_TRACK: usize = 8;
pub const MAX_ISSUE: usize = 100;
/// Most open-PR caps.
pub const MAX_CAPS: usize = 64;
const _: () = assert!(MAX_HEAD < MAX_POLICY);

/// `items` joined with ", " up to [`MAX_LIST`] bytes; the rest as "and N more".
fn capped(items: impl Iterator<Item = String>) -> String {
    let all: Vec<String> = items.collect();
    let mut out = String::new();
    for (i, item) in all.iter().enumerate() {
        let sep = if out.is_empty() { "" } else { ", " };
        if out.len() + sep.len() + item.len() > MAX_LIST {
            let _ = write!(out, "{sep}and {} more", all.len() - i);
            break;
        }
        out.push_str(sep);
        out.push_str(item);
    }
    out
}

/// `body` cut, marker included, to at most `max` bytes on a character boundary.
fn truncate_within(body: &str, max: usize) -> String {
    if body.len() <= max {
        return body.to_string();
    }
    if max < MARKER_MAX {
        return String::new();
    }
    // The marker's numbers are at most 20 digits each.
    let mut end = max - MARKER_MAX;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[... truncated by the bridge: {} of {} bytes shown]\n",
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
    fn policy_names_the_controller_for_missing_and_manual_review_routes() {
        let c = parse(
            r#"
[github]
branch_prefix = "codex/"
wrapper = "w"
repos = ["app","manual","spec","empty","missing","hgl_core","hgl_spec"]
spec_repos = ["spec"]
controller = "lead"
[github.review_pools.app]
tier2 = ["r1"]
[github.review_pools.manual]
manual = true
[github.review_pools.empty]
seats = []
"#,
        )
        .unwrap();
        assert_eq!(
            missing_review_routes(&c).collect::<Vec<_>>(),
            ["empty", "missing"]
        );
        let policy = render(&c);
        assert!(policy.contains(
            "Reviews by hand via lead: manual, spec, empty, missing, hgl_core, hgl_spec."
        ));
        assert!(policy.contains("app: tier2 r1"));
    }

    #[test]
    fn fleet_policy_round_trips_and_defaults_the_owner_only_list() {
        let c = parse("").unwrap();
        assert!(c.fleet.is_default());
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
        assert_eq!(c.fleet.prefer[0].class, Some(TaskClass::Simple));
        assert_eq!(parse_hours("22:00-06:00"), Some((1320, 360)));
        let back: Config = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        assert_eq!(back.fleet, c.fleet);
    }

    /// r6: 120 specification repositories overflowed 8 KiB and lost the cadence.
    #[test]
    fn a_large_gate_map_keeps_the_whole_protected_head_within_the_bound() {
        let mut c = parse("[console]\nlisten = \"127.0.0.1:8443\"\nurl = \"https://c.example\"\nstatus_every = \"1h\"\n[fleet]\nstatus_post_every = \"3h\"\n").unwrap();
        let long = |i: usize| format!("spec-{i:03}-{}", "r".repeat(40));
        c.github.spec_repos = (0..120).map(long).collect();
        for i in 0..120 {
            let mut g = c.github.gate.values().next().cloned().unwrap();
            g.owner_bar = true;
            g.review_receipt = i % 2 == 0;
            c.github.gate.insert(long(i), g);
        }
        // The most owner-only text validation allows.
        c.fleet.owner_only = (0..MAX_ROWS)
            .map(|i| format!("{i:02} {}", "a".repeat(MAX_OWNER_ONLY / MAX_ROWS - 6)))
            .collect();
        c.validate().unwrap();
        c.fleet.prefer = vec![
            Preference {
                work: Some("w".repeat(150)),
                note: Some("n".repeat(150)),
                seats: vec![Seat::new("w1").unwrap()],
                ..Default::default()
            };
            MAX_ROWS
        ];
        let p = render(&c);
        assert!(p.len() <= MAX_POLICY, "{}", p.len());
        let head_end = p.find("- Open-PR caps").unwrap();
        assert!(head_end <= MAX_HEAD, "{head_end}");
        for needle in [
            "- Ticks: every 1h (`[console] status_every`); status post every 3h",
            &format!("{:02} aaa", MAX_ROWS - 1),
            "routed by hand: spec-000-",
            "more; no receipt required",
            "more.\n",
            "[... truncated by the bridge",
        ] {
            assert!(p.contains(needle), "missing {needle:?} in\n{p}");
        }
    }

    /// r6: 200 open-PR caps pushed the only tracked programme out of the policy.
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
        c.validate().unwrap();
        let p = render(&c);
        assert!(p.len() <= MAX_POLICY, "{}", p.len());
        assert!(
            p.contains("- Tracked programmes (tick step 8): demo#7 through phase 6."),
            "{p}"
        );
        assert!(p.contains("[... truncated by the bridge"));
        let mut too_many = c.fleet.clone();
        too_many.open_prs.insert("one-more".into(), 1);
        assert!(too_many.validate().is_err());
        let mut long = c.fleet.clone();
        long.track[0].issue = format!("{}#7", "r".repeat(MAX_ISSUE));
        assert!(long.validate().is_err());
    }

    /// r6: raw-byte limits passed decomposed owner-only actions whose escaped rendering,
    /// with full gate lists and eight programmes, made the protected head exceed 8 KiB.
    #[test]
    fn the_protected_head_is_checked_as_rendered() {
        let mut c = parse("").unwrap();
        let long = |i: usize| format!("repo-{i:03}-{}", "r".repeat(40));
        c.github.spec_repos = (0..120).map(long).collect();
        for i in 0..120 {
            let mut g = c.github.gate.values().next().cloned().unwrap();
            g.owner_bar = true;
            g.review_receipt = i % 2 == 0;
            c.github.gate.insert(long(i), g);
        }
        c.fleet.track = (1..=MAX_TRACK)
            .map(|i| Track {
                issue: format!("{}#{i}", "t".repeat(80)),
                through: Some(6),
                note: None,
            })
            .collect();
        // Raw: 32 actions of 41 bytes, well under MAX_OWNER_ONLY; rendered: 7 bytes per mark.
        c.fleet.owner_only = (0..MAX_ROWS)
            .map(|i| {
                format!(
                    "{}{}",
                    char::from(b'a' + (i % 26) as u8),
                    "\u{301}".repeat(20)
                )
            })
            .collect();
        c.fleet.validate().unwrap();
        let head = render_head(&c);
        assert!(head.len() > MAX_HEAD, "{}", head.len());
        let err = c.validate().unwrap_err().to_string();
        assert!(err.contains("renders to"), "{err}");
        // Unvalidated, it is still cut to the bound rather than overflow it.
        assert!(render(&c).len() <= MAX_POLICY, "{}", render(&c).len());
        // The same shape in ASCII passes, and renders within the bound.
        c.fleet.owner_only = (0..MAX_ROWS).map(|i| format!("action {i}")).collect();
        c.validate().unwrap();
        assert!(render(&c).len() <= MAX_POLICY);
    }

    #[test]
    fn compiler_preferences_cannot_add_a_review_round() {
        let mut c = parse("").unwrap();
        c.fleet.prefer.push(Preference {
            work: Some("review: final pre-land check, required for every compiler PR".into()),
            seats: vec![Seat::new("r1").unwrap()],
            ..Default::default()
        });
        let policy = render(&c);
        let (rules, preferences) = policy.split_once("Work preferences").unwrap();
        assert!(rules.contains(
            "ROLE-11 overrides conflicting preferences and notes, including on compiler PRs"
        ));
        assert!(rules.contains("independent AGY Neon first at each head, with Sol as fallback"));
        assert!(rules.contains(
            "high-effort Astra final from another seat only for complex GPT-only code with Sol as the sole valid reviewer at that head"
        ));
        assert!(preferences.contains("seats r1"));
    }

    #[test]
    fn the_hgl_fleet_example_is_valid() {
        let c = parse(include_str!("../../../examples/hgl-fleet.toml")).unwrap();
        assert_eq!(c.fleet.open_prs["hgl-ai"], 4);
        assert_eq!(c.fleet.track[0].issue, "hgl-ai#728");
        assert_eq!(c.fleet.track[0].through, Some(6));
        assert_eq!(c.fleet.prefer[0].class, Some(TaskClass::Simple));
        assert_eq!(c.fleet.owner_only, default_owner_only());
        // The runbook's reviewer choice reads the `review:` rows; the cut must keep them.
        // Each row whole, in order, with its ordered models and note; the last row included.
        let policy = render(&c);
        let rows = [
            "  - any class, work review: hgl_spec and hgl_core PRs: models gpt-6.2-astra, gemini-4-carbon (Astra high, then Carbon high (hgl-ai#641); land on architect sign-off or exact-head owner approval, all its owner questions cleared; reviewer family other than the architect)\n",
            "  - any class, work review: Kimi-authored code: models gemini-4-neon, gemini-4-carbon (Carbon only for very complicated reviews)\n",
            "  - any class, work review: substantive work: models gpt-6.2-astra (review bot off: reviewer seats are the review; old bot threads go to hgl-ai#756)\n",
            "  - any class, work review: routine changes and merge checks: models kimi-code/k3.1-pro (prefer DeepSeek off-peak (hgl-ai#545); review bot off: old bot threads go to hgl-ai#756)\n",
        ];
        let mut at = 0;
        for row in rows {
            let i = policy[at..]
                .find(row)
                .unwrap_or_else(|| panic!("missing or out of order {row:?} in\n{policy}"));
            at += i + row.len();
        }
        assert!(policy.ends_with(rows[3]), "{policy}");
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
}
