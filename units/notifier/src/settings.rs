//! The unit's settings: `[notifier]` of the host file. The file is read again before each
//! message, each pass of the sender and each health check, so a change needs no restart.
//! A bad value keeps the last good one of its own key, and the health check names both.
//! After the coordinator's `tuning.rs`.

use std::{
    ops::RangeInclusive,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use hgl_ai_kit::{
    Check, Doc, Hub, Revision,
    hub::{self, About, is_repo},
    settings,
};
use serde::Serialize;
use serde_json::Value as Json;
use toml::{Table, Value};

use crate::{
    channel::Notify,
    notify::{shown_server, shown_url},
    redact,
};

const FIX: &str = "correct [notifier] in the host file, no restart is needed";
/// Upper bound on stall repeat intervals (7 days), preventing duration overflow.
pub const MAX_STALL_REPEAT_SECS: u64 = 604_800;

/// `[notifier.tuning]`, each figure with a default and a range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Tuning {
    /// Maximum EVT steps per digest or question read.
    pub event_batch: u32,
    /// Seconds for one channel's attempt, the secret read included.
    pub attempt_seconds: u32,
    /// Seconds until an item that no channel took is tried again. The wait doubles.
    pub retry_min_seconds: u32,
    /// Seconds up to which that wait doubles.
    pub retry_max_seconds: u32,
    /// Characters kept of a notification's title.
    pub title_chars: u32,
    /// Days for which the record of an item that is over is kept.
    pub keep_days: u32,
    /// The first start on a hub: minutes back from it whose events are still sent.
    pub first_start_minutes: u32,
    /// Headlines of a release that its message shows; the rest are counted.
    pub release_headlines: u32,
    /// Seconds until an active stall is pushed again. The wait doubles.
    pub stall_repeat_min_seconds: u32,
    /// Seconds up to which an active stall's repeat wait doubles.
    pub stall_repeat_max_seconds: u32,
    /// Minutes that events are gathered, or wait for the deputy, at most, whatever the rules say.
    pub wake_most_minutes: u32,
    /// Bytes of a row as JSON that the record of wakes keeps as it is. A longer one is kept as
    /// its event and a digest.
    pub wake_row_bytes: u32,
    // The local tuning representation covers host-file keys. The rules-only values
    // are included separately in running service health.
    #[serde(skip)]
    pub wake_gather_minutes: u32,
    #[serde(skip)]
    pub gate_speed_hours: u32,
    #[serde(skip)]
    pub target_ms: u32,
    #[serde(skip)]
    pub digest_questions: u32,
    #[serde(skip)]
    pub digest_listed: u32,
    #[serde(skip)]
    pub release_listed: u32,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            event_batch: 256,
            attempt_seconds: 10,
            retry_min_seconds: 30,
            retry_max_seconds: 1800,
            title_chars: 200,
            keep_days: 30,
            first_start_minutes: 60,
            release_headlines: 5,
            stall_repeat_min_seconds: 3600,
            stall_repeat_max_seconds: 28_800,
            wake_most_minutes: 1440,
            wake_row_bytes: 1024,
            wake_gather_minutes: 5,
            gate_speed_hours: 24,
            target_ms: 900_000,
            digest_questions: crate::digest::QUESTIONS as u32,
            digest_listed: 10,
            release_listed: 10,
        }
    }
}

struct Key {
    name: &'static str,
    range: RangeInclusive<u32>,
    slot: fn(&mut Tuning) -> &mut u32,
}

const KEYS: [Key; 12] = [
    Key {
        name: "event_batch",
        range: 1..=4096,
        slot: |t| &mut t.event_batch,
    },
    Key {
        name: "attempt_seconds",
        range: 1..=120,
        slot: |t| &mut t.attempt_seconds,
    },
    Key {
        name: "retry_min_seconds",
        range: 1..=3600,
        slot: |t| &mut t.retry_min_seconds,
    },
    Key {
        name: "retry_max_seconds",
        range: 1..=86_400,
        slot: |t| &mut t.retry_max_seconds,
    },
    Key {
        name: "title_chars",
        range: 20..=1000,
        slot: |t| &mut t.title_chars,
    },
    Key {
        name: "keep_days",
        // The hub holds an event for 14 days. Its item outlasts it, so that no event
        // which comes again is sent twice.
        range: 15..=3650,
        slot: |t| &mut t.keep_days,
    },
    Key {
        name: "first_start_minutes",
        range: 0..=20_160,
        slot: |t| &mut t.first_start_minutes,
    },
    Key {
        name: "release_headlines",
        range: 1..=20,
        slot: |t| &mut t.release_headlines,
    },
    Key {
        name: "stall_repeat_min_seconds",
        range: 1..=86_400,
        slot: |t| &mut t.stall_repeat_min_seconds,
    },
    Key {
        name: "stall_repeat_max_seconds",
        range: 1..=604_800,
        slot: |t| &mut t.stall_repeat_max_seconds,
    },
    Key {
        name: "wake_most_minutes",
        // Less than the 14 days for which the hub holds an event, and the least `keep_days`.
        range: 1..=10_080,
        slot: |t| &mut t.wake_most_minutes,
    },
    Key {
        name: "wake_row_bytes",
        // The least is above a row that is an event and a digest.
        range: 512..=16_384,
        slot: |t| &mut t.wake_row_bytes,
    },
];

impl Tuning {
    pub(crate) fn batch(self) -> std::num::NonZeroUsize {
        std::num::NonZeroUsize::new(self.event_batch as usize)
            .unwrap_or(std::num::NonZeroUsize::MIN)
    }

    /// Take each good value of the table, and the default of each key it leaves out.
    fn apply(&mut self, table: Option<&Value>, bad: &mut Vec<String>) {
        let empty = Table::new();
        let table = match table {
            None => &empty,
            Some(Value::Table(t)) => t,
            Some(_) => return bad.push("tuning is not a table".into()),
        };
        for Key { name, range, slot } in &KEYS {
            let given = match table.get(*name) {
                None => {
                    *slot(self) = *slot(&mut Self::default());
                    continue;
                }
                Some(Value::Integer(n)) => {
                    if let Some(n) = u32::try_from(*n).ok().filter(|n| range.contains(n)) {
                        *slot(self) = n;
                        continue;
                    }
                    n.to_string()
                }
                Some(other) => format!("a {}", other.type_str()),
            };
            bad.push(format!(
                "{name} is {given}, not an integer from {} to {}",
                range.start(),
                range.end()
            ));
        }
        unknown(table, |name| KEYS.iter().any(|k| k.name == name), bad);
    }

    /// The wait after the attempt number `tried`, from 1 (v2's `p1_backoff`).
    pub fn backoff(&self, tried: u32) -> chrono::Duration {
        let (min, max) = (
            u64::from(self.retry_min_seconds),
            u64::from(self.retry_max_seconds),
        );
        let doubled = min.saturating_mul(1 << tried.saturating_sub(1).min(32));
        chrono::Duration::seconds(doubled.min(max.max(min)) as i64)
    }

    /// The wait after push number `pushed` (from 1) before an active stall is pushed again.
    /// `rule_every_secs` overrides the base wait when `doc.rules.stall_limits` names one,
    /// clamped to `1..=MAX_STALL_REPEAT_SECS` so a large rule value never overflows.
    pub fn stall_backoff(&self, pushed: u32, rule_every_secs: Option<u64>) -> chrono::Duration {
        let min = rule_every_secs
            .unwrap_or(u64::from(self.stall_repeat_min_seconds))
            .clamp(1, MAX_STALL_REPEAT_SECS);
        let max = u64::from(self.stall_repeat_max_seconds).clamp(min, MAX_STALL_REPEAT_SECS);
        let doubled = min.saturating_mul(1_u64 << pushed.saturating_sub(1).min(32));
        chrono::Duration::seconds(doubled.min(max) as i64)
    }

    pub fn attempt(&self) -> Duration {
        Duration::from_secs(self.attempt_seconds.into())
    }

    fn shown(self) -> String {
        let values = serde_json::to_value(self).expect("tuning is JSON");
        let defaults = serde_json::to_value(Self::default()).expect("tuning defaults are JSON");
        KEYS.iter()
            .map(|k| {
                format!(
                    "{} {} (default {})",
                    k.name, values[k.name], defaults[k.name]
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn unknown(table: &Table, known: impl Fn(&str) -> bool, bad: &mut Vec<String>) {
    for name in table.keys().filter(|name| !known(name)) {
        bad.push(format!("unknown key {}", redact::line(name)));
    }
}

/// The values in force.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    /// Tried in this order; the first that accepts is used.
    pub notify: Vec<Notify>,
    /// The console's origin, without a trailing slash.
    pub console_url: Option<String>,
    /// Where an issue or a pull request is read, with `{repo}` and `{n}`.
    pub issue_url: Option<String>,
    /// The repositories of the hourly gate-speed report. The first is the release
    /// repository, whose times end the freeze. None: there is no such report.
    pub gate_speed: Vec<String>,
    pub tuning: Tuning,
}

fn repositories<'a>(
    values: Option<impl Iterator<Item = Option<&'a str>>>,
) -> Result<Vec<String>, String> {
    values
        .and_then(|values| {
            values
                .map(|value| value.filter(|s| is_repo(s)).map(str::to_owned))
                .collect()
        })
        .ok_or_else(|| "gate_speed is not a list of repositories".into())
}

fn channels(v: &Value) -> Result<Vec<Notify>, String> {
    let list = v.as_array().ok_or("notify is not a list of tables")?;
    let read = |(i, v): (usize, &Value)| {
        // The parser's error can quote the value, which can be a secret: not shown.
        let channel: Notify = v.clone().try_into().map_err(|_| {
            format!(
                "notify entry {} is not a channel: see units/notifier/README.md",
                i + 1
            )
        })?;
        channel
            .check()
            .map_err(|why| format!("notify entry {}: {why}", i + 1))?;
        Ok(channel)
    };
    list.iter().enumerate().map(read).collect()
}

fn link(name: &str, v: &Value, holds: &[&str]) -> Result<String, String> {
    v.as_str()
        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
        .filter(|s| holds.iter().all(|part| s.contains(part)))
        .map(|s| s.trim_end_matches('/').to_owned())
        .ok_or_else(|| {
            let holds: String = holds.iter().map(|part| format!(" with {part}")).collect();
            format!("{name} is not an http(s) address{holds}")
        })
}

impl Settings {
    fn apply(&mut self, table: &Table) -> Vec<String> {
        let mut bad = Vec::new();
        match table.get("notify").map(channels) {
            None => self.notify.clear(),
            Some(Ok(channels)) => self.notify = channels,
            Some(Err(why)) => bad.push(why),
        }
        for (name, holds, slot) in [
            ("console_url", &[][..], &mut self.console_url),
            ("issue_url", &["{repo}", "{n}"][..], &mut self.issue_url),
        ] {
            match table.get(name).map(|v| link(name, v, holds)) {
                None => *slot = None,
                Some(Ok(url)) => *slot = Some(url),
                Some(Err(why)) => bad.push(why),
            }
        }
        match table
            .get("gate_speed")
            .map(|v| repositories(v.as_array().map(|values| values.iter().map(Value::as_str))))
        {
            None => self.gate_speed.clear(),
            Some(Ok(repos)) => self.gate_speed = repos,
            Some(Err(why)) => bad.push(why),
        }
        self.tuning.apply(table.get("tuning"), &mut bad);
        let known = [
            "hub",
            "notify",
            "console_url",
            "issue_url",
            "gate_speed",
            "tuning",
        ];
        unknown(table, |name| known.contains(&name), &mut bad);
        bad
    }

    fn apply_rules(&mut self, rules: &Json) -> Result<(), String> {
        let Some(section) = rules.get("notifier") else {
            return Ok(());
        };
        if !section.is_object() {
            return Err("notifier must be an object".into());
        }
        let t = &mut self.tuning;
        for Key { name, range, slot } in &KEYS {
            // doc.rules.v2 has no batch-size override.
            if *name == "event_batch" {
                continue;
            }
            rule_integer(section, name, range.clone(), slot(t))?;
        }
        for (min, max, lower, upper) in [
            (
                "retry_min_seconds",
                "retry_max_seconds",
                t.retry_min_seconds,
                t.retry_max_seconds,
            ),
            (
                "stall_repeat_min_seconds",
                "stall_repeat_max_seconds",
                t.stall_repeat_min_seconds,
                t.stall_repeat_max_seconds,
            ),
        ] {
            if (section.get(min).is_some() || section.get(max).is_some()) && lower > upper {
                return Err(format!("effective {min} exceeds {max}"));
            }
        }
        rule_integer(
            section,
            "wake_gather_minutes",
            0..=u32::MAX,
            &mut t.wake_gather_minutes,
        )?;
        rule_integer(
            section,
            "gate_speed_hours",
            1..=8760,
            &mut t.gate_speed_hours,
        )?;
        rule_integer(section, "target_ms", 1..=u32::MAX, &mut t.target_ms)?;
        for (group, key, slot) in [
            ("digest", "questions", &mut t.digest_questions),
            ("digest", "listed", &mut t.digest_listed),
            ("release", "listed", &mut t.release_listed),
        ] {
            if let Some(section) = section.get(group) {
                if !section.is_object() {
                    return Err(format!("notifier.{group} must be an object"));
                }
                rule_integer(section, key, 1..=u32::MAX, slot)
                    .map_err(|why| format!("notifier.{group}.{why}"))?;
            }
        }
        if let Some(repos) = section.get("gate_speed") {
            self.gate_speed = repositories(
                repos
                    .as_array()
                    .map(|values| values.iter().map(Json::as_str)),
            )?;
        }
        Ok(())
    }

    /// Where the owner reads of it: the thread on the console, or else the issue or pull
    /// request, or else the console's front page (v2's `thread_link` and `on_status_from`).
    pub fn link(&self, about: Option<&About>) -> String {
        let console = self.console_url.as_deref();
        let Some(about) = about else {
            return console.map(|url| format!("{url}/")).unwrap_or_default();
        };
        if let (Some(url), Some(ask)) = (console, &about.ask) {
            return format!("{url}/#thread/{ask}");
        }
        if let (Some(url), Some(repo), Some(n)) =
            (&self.issue_url, &about.repo, about.pr.or(about.issue))
        {
            return url.replace("{repo}", repo).replace("{n}", &n.to_string());
        }
        console.map(|url| format!("{url}/")).unwrap_or_default()
    }

    fn shown(&self) -> String {
        let channels: Vec<_> = self
            .notify
            .iter()
            .map(|c| match c {
                Notify::Ntfy { url, .. } => format!("ntfy {}", shown_server(url)),
                Notify::Slack { .. } => "slack".into(),
                Notify::Email { smtp, .. } => format!("email {smtp}"),
            })
            .collect();
        let url = |v: &Option<String>| v.as_deref().map_or("none".into(), shown_url);
        format!(
            "channels: {}; console_url {}, issue_url {}, gate_speed {}, {}",
            match channels.is_empty() {
                true => "none".into(),
                false => channels.join(", "),
            },
            url(&self.console_url),
            url(&self.issue_url),
            match self.gate_speed.is_empty() {
                true => "none".into(),
                false => self.gate_speed.join(", "),
            },
            self.tuning.shown()
        )
    }
}

fn rule_integer(
    section: &Json,
    name: &str,
    range: RangeInclusive<u32>,
    slot: &mut u32,
) -> Result<(), String> {
    if let Some(value) = section.get(name) {
        *slot = value
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| range.contains(n))
            .ok_or_else(|| {
                format!(
                    "{name} must be an integer from {} to {}",
                    range.start(),
                    range.end()
                )
            })?;
    }
    Ok(())
}

struct Operating {
    issued: u64,
    applied: u64,
    overlapping_through: u64,
    generation_floor: u64,
    revision: Option<Revision>,
    rules: hub::Result<Option<Arc<Json>>>,
    last: Option<(Tuning, Vec<String>)>,
    bad: Option<String>,
}

impl Default for Operating {
    fn default() -> Self {
        Self {
            issued: 0,
            applied: 0,
            overlapping_through: 0,
            generation_floor: 0,
            revision: None,
            rules: Ok(None),
            last: None,
            bad: None,
        }
    }
}

impl Operating {
    fn accept(
        &mut self,
        request: u64,
        local: Settings,
        rules: hub::Result<Option<Doc>>,
    ) -> Settings {
        let revision = rules
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .map(|doc| doc.revision);
        // Revisions order overlapping reads. A read started after the last
        // accepted result can see a replacement bucket with smaller revisions.
        let stale = request <= self.generation_floor
            || (request <= self.overlapping_through
                && match (revision, self.revision) {
                    (Some(new), Some(old)) if new != old => new < old,
                    _ => request < self.applied,
                });
        if stale {
            return self.last_usable(local);
        }
        self.applied = self.applied.max(request);
        self.overlapping_through = self.issued;
        if matches!(rules, Ok(None))
            || revision
                .zip(self.revision)
                .is_some_and(|(new, old)| new < old)
        {
            // Reads already in flight may still carry revisions from the old bucket.
            self.generation_floor = self.issued;
        }
        // Errors have no revision and leave the previous document's ordering intact.
        if rules.is_ok() {
            self.revision = revision;
        }
        let rules = rules.map(|doc| doc.map(|doc| Arc::new(doc.value)));
        let settings = self.effective(
            local,
            rules
                .as_ref()
                .map(|doc| doc.as_deref().unwrap_or(&Json::Null))
                .map_err(|_| "could not read the rules record".into()),
        );
        self.rules = rules;
        settings
    }

    fn effective(&mut self, local: Settings, rules: Result<&Json, String>) -> Settings {
        let mut proposed = local.clone();
        self.bad = rules.and_then(|rules| proposed.apply_rules(rules)).err();
        if self.bad.is_none() {
            self.last = Some((proposed.tuning, proposed.gate_speed.clone()));
            return proposed;
        }
        self.last_usable(local)
    }

    fn last_usable(&self, mut local: Settings) -> Settings {
        if let Some((tuning, repos)) = &self.last {
            local.tuning = Tuning {
                event_batch: local.tuning.event_batch,
                ..*tuning
            };
            local.gate_speed.clone_from(repos);
        }
        local
    }

    fn check(settings: &Settings, bad: Option<&str>) -> Check {
        let t = settings.tuning;
        let shown = format!(
            "gate_speed {:?}, {}, wake_gather_minutes {}, gate_speed_hours {}, target_ms {}, digest.questions {}, digest.listed {}, release.listed {}",
            settings.gate_speed,
            t.shown(),
            t.wake_gather_minutes,
            t.gate_speed_hours,
            t.target_ms,
            t.digest_questions,
            t.digest_listed,
            t.release_listed
        );
        match bad {
            Some(why) => Check::warn(
                "operating settings",
                format!("{why}; in force: {shown}"),
                "see hgl-ai rules show",
            ),
            None => Check::ok("operating settings", shown),
        }
    }
}

/// The settings in force, kept with the file that they come from.
#[derive(Default)]
pub struct Live {
    path: Option<PathBuf>,
    state: Mutex<InForce>,
    operating: Mutex<Operating>,
}

#[derive(Default)]
struct InForce {
    settings: Settings,
    bad: Vec<String>,
}

impl Live {
    pub fn at(path: PathBuf) -> Self {
        let live = Self {
            path: Some(path),
            ..Self::default()
        };
        live.refresh();
        live
    }

    /// Without a file: for a test.
    pub fn fixed(settings: Settings) -> Self {
        let state = InForce {
            settings,
            bad: Vec::new(),
        };
        Self {
            path: None,
            state: Mutex::new(state),
            ..Self::default()
        }
    }

    fn state(&self) -> MutexGuard<'_, InForce> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Read the file again. One that cannot be read whole, such as one half written,
    /// changes nothing.
    pub fn refresh(&self) -> Settings {
        let read = self
            .path
            .as_ref()
            .map(|path| settings::load_from::<Table>(path, "notifier"));
        let mut state = self.state();
        match read {
            None => {}
            Some(Ok(table)) => state.bad = state.settings.apply(&table),
            // The parser's error can quote the file, so it is not shown.
            Some(Err(_)) => {
                state.bad = vec!["the host file does not hold a readable [notifier]".into()];
            }
        }
        state.settings.clone()
    }

    pub(crate) async fn effective(&self, hub: &dyn Hub) -> Settings {
        self.read_rules(hub).await.1
    }

    pub(crate) async fn read_rules(
        &self,
        hub: &dyn Hub,
    ) -> (hub::Result<Option<Arc<Json>>>, Settings, Option<String>) {
        let request = {
            let mut operating = self
                .operating
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            operating.issued += 1;
            operating.issued
        };
        let rules = hub.doc_get(crate::service::RULES).await;
        let local = self.refresh();
        let mut operating = self
            .operating
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let settings = operating.accept(request, local, rules);
        (operating.rules.clone(), settings, operating.bad.clone())
    }

    pub(crate) fn operating_check(settings: &Settings, bad: Option<&str>) -> Check {
        Operating::check(settings, bad)
    }

    /// The values in force, and what the file asks for in vain.
    pub fn checks(&self) -> Vec<Check> {
        let settings = self.refresh();
        let shown = settings.shown();
        let mut checks = vec![match &self.state().bad[..] {
            [] => Check::ok("settings", shown),
            bad => Check::warn(
                "settings",
                format!("{}; in force: {shown}", bad.join("; ")),
                FIX,
            ),
        }];
        if settings.notify.is_empty() {
            checks.push(Check::warn(
                "channels",
                "no channel is set, so nothing reaches the owner",
                "add [[notifier.notify]] to the host file, no restart is needed",
            ));
        }
        checks
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_size_follows_the_file_even_when_rules_are_unavailable() {
        let mut operating = Operating::default();
        let mut local = Settings::default();
        local.tuning.event_batch = 32;
        let rules = serde_json::json!({"notifier":{"event_batch":64,"title_chars":80}});
        let active = operating.effective(local.clone(), Ok(&rules));
        assert_eq!(active.tuning.batch().get(), 32);
        assert_eq!(active.tuning.title_chars, 80);
        local.tuning.event_batch = 128;
        let fallback = operating.effective(local, Err("unavailable".into()));
        assert_eq!(fallback.tuning.batch().get(), 128);
        assert_eq!(fallback.tuning.title_chars, 80);
    }

    #[test]
    fn rules_validate_the_effective_retry_pair_against_the_file() {
        let mut local = Settings::default();
        local.tuning.retry_min_seconds = 45;
        let mut operating = Operating::default();
        let valid = serde_json::json!({ "notifier": { "retry_max_seconds": 60 } });
        let active = operating.effective(local.clone(), Ok(&valid));
        assert_eq!(active.tuning.retry_max_seconds, 60);
        let invalid = serde_json::json!({ "notifier": { "retry_max_seconds": 40 } });
        assert_eq!(operating.effective(local.clone(), Ok(&invalid)), active);
        assert_eq!(
            operating.bad.as_deref(),
            Some("effective retry_min_seconds exceeds retry_max_seconds")
        );
        assert_eq!(operating.effective(local.clone(), Ok(&Json::Null)), local);
    }

    #[tokio::test]
    async fn a_delayed_rules_read_does_not_hold_up_another_reader() {
        let bus = hgl_ai_kit::hub::memory::MemoryHub::scripted().0;
        let live = Live::default();
        let hub = bus.connect("notifier");
        let rules = bus.connect("rules");
        let name = crate::service::RULES;
        let revision = rules.doc_create(name, serde_json::json!({})).await.unwrap();
        let gate = bus.gate(&format!("get:{name}"));

        let (slow, ()) = tokio::join!(live.read_rules(&hub), async {
            gate.reached().await;
            rules
                .doc_update(
                    name,
                    serde_json::json!({
                        "notifier": { "title_chars": 81 },
                    }),
                    revision,
                )
                .await
                .unwrap();
            assert_eq!(live.effective(&hub).await.tuning.title_chars, 81);
            gate.open();
        });
        let (doc, settings, _) = slow;
        assert_eq!(settings.tuning.title_chars, 81);
        assert_eq!(doc.unwrap().unwrap()["notifier"]["title_chars"], 81);
    }

    #[test]
    fn rules_snapshot_survives_stale_reads_and_restarts_after_absence() {
        let mut operating = Operating {
            issued: 5,
            ..Operating::default()
        };
        let doc = |revision, title_chars| {
            Ok(Some(Doc {
                name: crate::service::RULES.into(),
                revision: Revision(revision),
                created: hgl_ai_kit::Time::UNIX_EPOCH,
                value: serde_json::json!({ "notifier": { "title_chars": title_chars } }),
            }))
        };
        let snapshot = |operating: &mut Operating, request, read, expected| {
            let settings = operating.accept(request, Settings::default(), read);
            assert_eq!(settings.tuning.title_chars, expected);
            if let Ok(Some(doc)) = &operating.rules {
                assert_eq!(doc["notifier"]["title_chars"], expected);
            }
        };
        snapshot(&mut operating, 2, doc(10, 100), 100);
        snapshot(&mut operating, 1, doc(11, 110), 110);
        snapshot(
            &mut operating,
            3,
            Err(hgl_ai_kit::HubError::Invalid("rules read failed".into())),
            110,
        );
        snapshot(&mut operating, 4, doc(10, 100), 110);
        assert!(operating.rules.is_err());
        snapshot(&mut operating, 5, Ok(None), Tuning::default().title_chars);
        snapshot(
            &mut operating,
            4,
            doc(12, 120),
            Tuning::default().title_chars,
        );
        assert!(matches!(operating.rules, Ok(None)));
        operating.issued = 6;
        snapshot(&mut operating, 6, doc(1, 50), 50);
        operating.issued = 7;
        snapshot(&mut operating, 7, doc(30, 130), 130);
        operating.issued = 8;
        snapshot(&mut operating, 8, doc(1, 51), 51);
    }

    fn table(text: &str) -> Table {
        toml::from_str(text).unwrap()
    }

    /// v2's `crates/config/src/console.rs`: the channels parse, and an unknown field of
    /// one is refused.
    #[test]
    fn the_channels_of_v2_parse() {
        let mut s = Settings::default();
        let text = r#"
            [[notify]]
            kind = "ntfy"
            url = "https://ntfy.example.com/topic"
            token_file = "~/ntfy.token"
            [[notify]]
            kind = "slack"
            webhook_file = "~/slack.url"
            [[notify]]
            kind = "email"
            smtp = "smtp.example.com:587"
            from = "console@example.com"
            to = ["owner@example.com"]
        "#;
        assert!(s.apply(&table(text)).is_empty());
        // Health names the server of an ntfy channel, not its topic.
        let shown = s.shown();
        assert!(
            shown.contains("ntfy https://ntfy.example.com/[topic], slack"),
            "{shown}"
        );
        let kinds: Vec<_> = s.notify.iter().map(Notify::kind).collect();
        assert_eq!(kinds, ["ntfy", "slack", "email"]);
        assert!(matches!(
            s.notify[2],
            Notify::Email {
                tls: crate::channel::SmtpTls::Starttls,
                ..
            }
        ));
        // A bad channel keeps the ones in force, and no value of it is shown.
        for bad in [
            "kind = \"ntfy\"\nurl = \"SECRET\"",
            "kind = \"ntfy\"\nurl = \"https://x\"\nextra = \"SECRET\"",
            "kind = \"SECRET\"",
            "kind = \"email\"\nsmtp = \"SECRET\"\nfrom = \"a@example.com\"\nto = [\"SECRET\"]",
            "kind = \"email\"\nsmtp = \"a:25\"\nfrom = \"SECRET\"\nto = []",
        ] {
            let found = s.apply(&table(&format!("[[notify]]\n{bad}")));
            assert_eq!((found.len(), s.notify.len()), (1, 3), "{bad}: {found:?}");
            assert!(!found[0].contains("SECRET"), "{found:?}");
        }
        // Taken out of the file, they are gone.
        assert!(s.apply(&Table::new()).is_empty());
        assert_eq!(s, Settings::default());
    }

    #[test]
    fn a_bad_value_keeps_the_last_good_one_of_its_key() {
        let mut s = Settings::default();
        let good = "console_url = \"https://console.example/\"\n\
                    issue_url = \"https://forge.example/o/{repo}/issues/{n}\"\n\
                    [tuning]\nattempt_seconds = 5\nretry_min_seconds = 10\n\
                    retry_max_seconds = 100\ntitle_chars = 50\nkeep_days = 20\n\
                    first_start_minutes = 0";
        assert!(s.apply(&table(good)).is_empty());
        assert_eq!(s.console_url.as_deref(), Some("https://console.example"));
        let first = s.clone();
        let bad = "console_url = \"console\"\nissue_url = \"https://forge.example/{n}\"\n\
                   other = 1\n[tuning]\nattempt_seconds = 0\nretry_min_seconds = 3601\n\
                   retry_max_seconds = -1\ntitle_chars = 60\nkeep_days = 14\n\
                   first_start_minutes = \"1h\"\nmore = 1";
        let found = s.apply(&table(bad));
        assert_eq!(
            found,
            [
                "console_url is not an http(s) address",
                "issue_url is not an http(s) address with {repo} with {n}",
                "attempt_seconds is 0, not an integer from 1 to 120",
                "retry_min_seconds is 3601, not an integer from 1 to 3600",
                "retry_max_seconds is -1, not an integer from 1 to 86400",
                "keep_days is 14, not an integer from 15 to 3650",
                "first_start_minutes is a string, not an integer from 0 to 20160",
                "unknown key more",
                "unknown key other",
            ]
        );
        let mut want = first;
        want.tuning.title_chars = 60;
        assert_eq!(s, want);
        for k in &KEYS {
            for n in [*k.range.start(), *k.range.end()] {
                let mut t = Tuning::default();
                let mut bad = Vec::new();
                let one = table(&format!("{} = {n}", k.name));
                t.apply(Some(&Value::Table(one)), &mut bad);
                assert_eq!((*(k.slot)(&mut t), bad.len()), (n, 0), "{}", k.name);
            }
            assert!(k.range.contains((k.slot)(&mut Tuning::default())));
        }
    }

    #[test]
    fn the_repositories_of_the_gate_speed_report() {
        let mut s = Settings::default();
        let good = table("gate_speed = [\"demo\", \"tools\"]");
        assert!(s.apply(&good).is_empty());
        assert_eq!(s.gate_speed, ["demo", "tools"]);
        for bad in ["\"demo\"", "[\"demo\", 1]", "[\"a b\"]"] {
            let found = s.apply(&table(&format!("gate_speed = {bad}")));
            assert_eq!(found, ["gate_speed is not a list of repositories"]);
            assert_eq!(s.gate_speed, ["demo", "tools"], "{bad}");
        }
        assert!(s.shown().contains("gate_speed demo, tools,"));
        assert!(s.apply(&Table::new()).is_empty());
        assert!(s.gate_speed.is_empty());
    }

    /// v2's `p1_backoff`: it doubles after a failure, up to the maximum.
    #[test]
    fn the_wait_doubles_up_to_its_maximum() {
        let t = Tuning::default();
        let waits: Vec<_> = [1, 2, 3, 6, 7, 8, u32::MAX]
            .map(|tried| t.backoff(tried).num_seconds())
            .into();
        assert_eq!(waits, [30, 60, 120, 960, 1800, 1800, 1800]);
        let low = Tuning {
            retry_max_seconds: 1,
            ..t
        };
        assert_eq!(low.backoff(5).num_seconds(), 30);
    }

    #[test]
    fn stall_repeat_wait_doubles_up_to_its_maximum() {
        let t = Tuning::default();
        let waits: Vec<_> = [1, 2, 3, 4, 5, u32::MAX]
            .map(|pushed| t.stall_backoff(pushed, None).num_seconds())
            .into();
        assert_eq!(waits, [3600, 7200, 14_400, 28_800, 28_800, 28_800]);
        let ruled: Vec<_> = [1, 2, 3]
            .map(|pushed| t.stall_backoff(pushed, Some(600)).num_seconds())
            .into();
        assert_eq!(ruled, [600, 1200, 2400]);
        let capped = Tuning {
            stall_repeat_max_seconds: 60,
            ..t
        };
        assert_eq!(capped.stall_backoff(4, Some(300)).num_seconds(), 300);
        let huge = 10_000_000_000_000_000;
        let max = MAX_STALL_REPEAT_SECS as i64;
        assert_eq!(t.stall_backoff(1, Some(huge)).num_seconds(), max);
        assert_eq!(t.stall_backoff(u32::MAX, Some(u64::MAX)).num_seconds(), max);
    }

    #[test]
    fn a_file_changed_or_broken_while_the_unit_runs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.toml");
        let write = |text: &str| std::fs::write(&path, text).unwrap();
        write("[notifier]\n[notifier.tuning]\ntitle_chars = 40\n[other]\nx = 1");
        let live = Live::at(path.clone());
        assert_eq!(live.refresh().tuning.title_chars, 40);
        write("[notifier]\n[notifier.tuning]\ntitle_chars = 41");
        assert_eq!(live.refresh().tuning.title_chars, 41);
        write("[notifier\ntoken = \"SECRET\"");
        assert_eq!(live.refresh().tuning.title_chars, 41);
        let checks = live.checks();
        assert_eq!(checks[0].level, hgl_ai_kit::Level::Warn);
        assert!(checks[0].detail.contains("title_chars 41 (default 200)"));
        assert!(!checks[0].detail.contains("SECRET"));
        assert_eq!(checks[1].name, "channels");
    }

    #[test]
    fn the_link_is_where_the_owner_reads_it() {
        let mut s = Settings {
            console_url: Some("https://console.example".into()),
            issue_url: Some("https://forge.example/o/{repo}/issues/{n}".into()),
            ..Settings::default()
        };
        let mut about = About {
            repo: Some("demo".into()),
            issue: Some(12),
            ask: Some("q-0123abcd".into()),
            ..About::default()
        };
        assert_eq!(
            s.link(Some(&about)),
            "https://console.example/#thread/q-0123abcd"
        );
        about.ask = None;
        assert_eq!(
            s.link(Some(&about)),
            "https://forge.example/o/demo/issues/12"
        );
        about.pr = Some(40);
        assert_eq!(
            s.link(Some(&about)),
            "https://forge.example/o/demo/issues/40"
        );
        assert_eq!(s.link(None), "https://console.example/");
        s.issue_url = None;
        assert_eq!(s.link(Some(&about)), "https://console.example/");
        s.console_url = None;
        assert_eq!(s.link(Some(&about)), "");
    }

    #[test]
    fn shown_masks_url_credentials_query_and_fragment() {
        let mut s = Settings::default();
        let text = "\
            console_url = 'https://u:SECRET-CP@console.example/?k=SECRET-CQ#SECRET-CF'\n\
            issue_url = 'https://u:SECRET-IP@forge.example/{repo}/{n}?k=SECRET-IQ#SECRET-IF'\n";
        assert!(s.apply(&table(text)).is_empty());
        let shown = s.shown();
        let console = "console_url https://console.example/,";
        let issue = "issue_url https://forge.example/";
        assert!(shown.contains(console), "{shown}");
        assert!(shown.contains(issue), "{shown}");
        for secret in [
            "SECRET-CP",
            "SECRET-CQ",
            "SECRET-CF",
            "SECRET-IP",
            "SECRET-IQ",
            "SECRET-IF",
        ] {
            assert!(!shown.contains(secret), "{secret} in {shown}");
        }
    }
}
