//! Stalls (`evt.watcher.stall.v2`) and their re-notification on later `watch` ticks
//! (`evt.scheduler.tick.v1`): initial urgent push, deduplication, doubling repeat wait,
//! and clearing once a watch cycle passes without the stall.

use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_kit::{
    About, Check, Hub, HubError, Message, Revision, Time,
    adaptor::stamp::sha256_hex,
    clock::compact,
    hub::{self, nats::MAX_MESSAGE_BYTES},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, to_value};

use crate::{
    item::{Row, short},
    settings::Tuning,
};

pub const KIND: &str = "evt.watcher.stall";
pub const TICK: &str = "evt.scheduler.tick";
pub const WATCH_SCHEDULE: &str = "watch";
/// Active urgent stalls and recently processed ids. This unit's own document.
pub const RECORD: &str = "doc.notifier.stalls";

const KEPT: usize = 256;
const MOST_BYTES: usize = MAX_MESSAGE_BYTES;

/// One active urgent stall tracked across `watch` ticks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActiveStall {
    pub event_id: String,
    pub body: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<About>,
    #[serde(with = "compact")]
    pub first_seen: Time,
    #[serde(with = "compact")]
    pub last_seen: Time,
    pub seen_in_cycle: bool,
    pub pushed: u32,
    #[serde(with = "compact")]
    pub last_pushed: Time,
    #[serde(with = "compact")]
    pub next_push: Time,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Ledger {
    #[serde(default)]
    pub active: BTreeMap<String, ActiveStall>,
    #[serde(default)]
    pub seen_events: Vec<String>,
    #[serde(default)]
    pub seen_ticks: Vec<String>,
}

/// What the notifier should do when an `evt.watcher.stall` arrives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    /// This exact event id was already committed to the ledger.
    Duplicate,
    /// Do not push to the owner (not urgent, or active within its repeat wait).
    Suppress,
    /// Push to the owner (`repeat` is true when an active stall's repeat wait elapsed).
    Push { repeat: bool },
}

fn bytes(v: &impl Serialize) -> usize {
    serde_json::to_vec(v).expect("a stall ledger is JSON").len()
}

fn push_seen(list: &mut Vec<String>, id: &str) {
    list.push(id.to_owned());
    let over = list.len().saturating_sub(KEPT);
    list.drain(..over);
}

impl Ledger {
    fn fit(&mut self, most: usize) {
        if bytes(self) <= most {
            return;
        }
        let mut dropped = 0_usize;
        while bytes(self) > most && !self.active.is_empty() {
            let oldest = self
                .active
                .iter()
                .min_by_key(|(_, entry)| entry.last_seen)
                .map(|(k, _)| k.clone());
            let Some(oldest) = oldest else {
                break;
            };
            self.active.remove(&oldest);
            dropped += 1;
        }
        if dropped > 0 {
            tracing::warn!(
                "{RECORD} is full: {dropped} oldest active stalls dropped to fit the hub limit"
            );
        }
    }
}

/// Read the stall ledger from the hub. Missing document returns an empty ledger.
pub async fn load(hub: &dyn Hub) -> hub::Result<(Ledger, Option<Revision>)> {
    let Some(doc) = hub.doc_get(RECORD).await? else {
        return Ok((Ledger::default(), None));
    };
    let ledger: Ledger = serde_json::from_value(doc.value)
        .map_err(|e| HubError::Invalid(format!("{RECORD} is not a stall ledger: {e}")))?;
    Ok((ledger, Some(doc.revision)))
}

async fn change(hub: &dyn Hub, mut f: impl FnMut(&mut Ledger) -> bool) -> hub::Result<Ledger> {
    loop {
        let (mut ledger, at) = load(hub).await?;
        if !f(&mut ledger) {
            return Ok(ledger);
        }
        ledger.fit(MOST_BYTES);
        let value = to_value(&ledger).expect("a stall ledger is JSON");
        let written = match at {
            Some(at) => hub.doc_update(RECORD, value, at).await,
            None => hub.doc_create(RECORD, value).await,
        };
        match written {
            Ok(_) => return Ok(ledger),
            Err(HubError::Conflict { .. }) => {}
            Err(e) => return Err(e),
        }
    }
}

/// Decide whether an incoming `evt.watcher.stall` should push an item to the owner.
pub(crate) async fn decide(
    hub: &dyn Hub,
    msg: &Message,
    urgent: bool,
    at: Time,
) -> hub::Result<Decision> {
    let (ledger, _) = load(hub).await?;
    if ledger.seen_events.contains(&msg.env.id) {
        return Ok(Decision::Duplicate);
    }
    if !urgent {
        return Ok(Decision::Suppress);
    }
    let k = key(&msg.body);
    match ledger.active.get(&k) {
        None => Ok(Decision::Push { repeat: false }),
        Some(entry) if at >= entry.next_push => Ok(Decision::Push { repeat: true }),
        Some(_) => Ok(Decision::Suppress),
    }
}

/// Record a handled `evt.watcher.stall` in `doc.notifier.stalls`.
pub async fn record(
    hub: &dyn Hub,
    msg: &Message,
    urgent: bool,
    pushed: bool,
    at: Time,
    rules: &Value,
    tuning: &Tuning,
) -> hub::Result<()> {
    let k = key(&msg.body);
    let about = about(msg);
    let kind = text(&msg.body, "kind");
    let rule_every = rule_every_secs(rules, kind);
    change(hub, |ledger| {
        if ledger.seen_events.contains(&msg.env.id) {
            return false;
        }
        push_seen(&mut ledger.seen_events, &msg.env.id);
        if !urgent {
            return true;
        }
        match ledger.active.get_mut(&k) {
            Some(entry) => {
                entry.event_id = msg.env.id.clone();
                entry.body = msg.body.clone();
                entry.about = about.clone();
                entry.last_seen = at;
                entry.seen_in_cycle = true;
                if pushed {
                    entry.pushed = entry.pushed.saturating_add(1);
                    entry.last_pushed = at;
                    entry.next_push = at + tuning.stall_backoff(entry.pushed, rule_every);
                }
            }
            None => {
                let count = u32::from(pushed);
                let next = at + tuning.stall_backoff(count.max(1), rule_every);
                ledger.active.insert(
                    k.clone(),
                    ActiveStall {
                        event_id: msg.env.id.clone(),
                        body: msg.body.clone(),
                        about: about.clone(),
                        first_seen: at,
                        last_seen: at,
                        seen_in_cycle: true,
                        pushed: count.max(1),
                        last_pushed: at,
                        next_push: next,
                    },
                );
            }
        }
        true
    })
    .await
    .map(drop)
}

/// Advance the active stall ledger at the end of a `watch` tick: clear stalls not seen
/// during the previous cycle (resolved), reset the cycle flag on those still active, and
/// schedule the next repeat wait for any that were re-pushed on this tick.
pub async fn finish_tick(
    hub: &dyn Hub,
    tick_id: &str,
    at: Time,
    pushed_keys: &BTreeSet<&str>,
    rules: &Value,
    rows: &[Row],
    tuning: &Tuning,
) -> hub::Result<()> {
    change(hub, |ledger| {
        if ledger.seen_ticks.iter().any(|id| id == tick_id) {
            return false;
        }
        push_seen(&mut ledger.seen_ticks, tick_id);
        ledger.active.retain(|_, entry| {
            entry.seen_in_cycle && rows.iter().any(|r| r.matches(KIND, &entry.body))
        });
        for (k, entry) in &mut ledger.active {
            entry.seen_in_cycle = false;
            if pushed_keys.contains(k.as_str()) {
                entry.pushed = entry.pushed.saturating_add(1);
                entry.last_pushed = at;
                let rule_every = rule_every_secs(rules, text(&entry.body, "kind"));
                entry.next_push = at + tuning.stall_backoff(entry.pushed, rule_every);
            }
        }
        true
    })
    .await
    .map(drop)
}

/// Health check for active stall tracking.
pub async fn check(hub: &dyn Hub) -> Check {
    match load(hub).await {
        Ok((ledger, _)) => match ledger.active.len() {
            0 => Check::ok("stalls", "no active stall"),
            1 => Check::ok("stalls", "1 active stall tracked for re-notification"),
            n => Check::ok(
                "stalls",
                format!("{n} active stalls tracked for re-notification"),
            ),
        },
        Err(why) => Check::warn("stalls", why.to_string(), format!("inspect {RECORD}")),
    }
}

/// Deterministic item id for a stall re-pushed on `tick_id` (valid `doc.notifier.item.v1` id).
pub fn reminder_id(tick_id: &str, stall_key: &str) -> String {
    let digest = sha256_hex(format!("{tick_id}\0{stall_key}").as_bytes());
    format!("stall-{}", &digest[..16])
}

/// Parse a `doc.rules.stall_limits` duration (`<digits>[s|m|h|d]`) into positive seconds.
pub fn parse_duration(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let (digits, mult) = match s.as_bytes().last() {
        Some(b's') => (&s[..s.len() - 1], 1_u64),
        Some(b'm') => (&s[..s.len() - 1], 60_u64),
        Some(b'h') => (&s[..s.len() - 1], 3600_u64),
        Some(b'd') => (&s[..s.len() - 1], 86_400_u64),
        _ => (s, 1_u64),
    };
    let n: u64 = digits.parse().ok()?;
    let secs = n.checked_mul(mult)?;
    (secs > 0).then_some(secs)
}

/// Per-kind repeat interval from `doc.rules.stall_limits`, where the rules name one.
pub fn rule_every_secs(rules: &Value, kind: &str) -> Option<u64> {
    let limits = rules.get("stall_limits")?;
    let field = match kind {
        "disk" => "disk_alert_every",
        "unread_inbox" => "controller_inbox_alert_every",
        _ => return None,
    };
    parse_duration(limits.get(field)?.as_str()?)
}

/// What the stall is about, falling back to `body.task` or `body.repo`/`body.pr` when the
/// envelope omits `about`.
pub fn about(msg: &Message) -> Option<About> {
    if let Some(a) = &msg.env.about
        && (a.ask.is_some() || a.pr.is_some() || a.issue.is_some())
    {
        return Some(a.clone());
    }
    let b = &msg.body;
    if let (Some(repo), Some(issue)) = (b["task"]["repo"].as_str(), b["task"]["issue"].as_u64()) {
        return Some(About {
            repo: Some(repo.to_owned()),
            issue: Some(issue),
            ..About::default()
        });
    }
    if let (Some(repo), Some(pr)) = (b["repo"].as_str(), b["pr"].as_u64()) {
        return Some(About {
            repo: Some(repo.to_owned()),
            pr: Some(pr),
            head: b["head"].as_str().map(str::to_owned),
            ..About::default()
        });
    }
    msg.env.about.clone()
}

fn text<'a>(v: &'a Value, field: &str) -> &'a str {
    v[field].as_str().unwrap_or_default()
}

fn num(v: &Value, field: &str) -> String {
    v[field]
        .as_u64()
        .map(|n| n.to_string())
        .or_else(|| v[field].as_i64().map(|n| n.to_string()))
        .unwrap_or_default()
}

fn seat_parts_key(v: &Value) -> String {
    match text(v, "kind") {
        "worker" => format!(
            "worker:{}:{}#{}",
            text(v, "role"),
            text(v, "repo"),
            num(v, "issue")
        ),
        "control" => format!("control:{}", text(v, "name")),
        "topic" => format!(
            "topic:{}:{}#{}",
            text(v, "name"),
            text(v, "repo"),
            num(v, "issue")
        ),
        other => other.to_owned(),
    }
}

fn seat_parts_display(v: &Value) -> String {
    match text(v, "kind") {
        "worker" => format!(
            "{}-{}#{}",
            text(v, "role"),
            text(v, "repo"),
            num(v, "issue")
        ),
        "control" => text(v, "name").to_owned(),
        "topic" => format!(
            "{}-{}#{}",
            text(v, "name"),
            text(v, "repo"),
            num(v, "issue")
        ),
        other => other.to_owned(),
    }
}

/// Canonical deduplication key for an `evt.watcher.stall` body, naming the stalled thing
/// rather than moving counters or event ids.
pub fn key(b: &Value) -> String {
    let raw = match text(b, "kind") {
        "nightly" => format!(
            "nightly:{}:{}:{}:{}",
            text(b, "repo"),
            num(b, "due"),
            text(b, "platform"),
            text(b, "problem")
        ),
        "missing_bridge" => format!("missing_bridge:{}", text(b, "host")),
        "stale_bridge" => format!("stale_bridge:{}", text(b, "host")),
        "stuck_bridge" => format!("stuck_bridge:{}:{}", text(b, "host"), text(b, "instance")),
        "unreachable_builder" => format!("unreachable_builder:{}", text(b, "builder")),
        "non_active_builder" => format!("non_active_builder:{}", text(b, "builder")),
        "builder_restarts" => format!("builder_restarts:{}", text(b, "builder")),
        "shutdown_requeues" => format!("shutdown_requeues:{}", text(b, "builder")),
        "queued_build" => format!("queued_build:{}", text(b, "build_id")),
        "overdue_build" => format!(
            "overdue_build:{}:{}",
            text(b, "builder"),
            text(b, "build_id")
        ),
        "idle_priority_seat" | "priority_activity_unknown" => {
            format!("priority:{}", text(b, "incident"))
        }
        "dispatch_idle" => format!(
            "dispatch_idle:{}:{}",
            text(b, "seat"),
            text(&b["limit"], "name")
        ),
        "priority_evidence_unavailable" => {
            format!("priority_evidence_unavailable:{}", text(b, "reference"))
        }
        "disk" => format!("disk:{}:{}", text(b, "host"), text(b, "level")),
        "ready_stalled" => {
            let on = match text(b, "on") {
                "" => "review",
                on => on,
            };
            format!(
                "ready_stalled:{}#{}:{}:{on}",
                text(b, "repo"),
                num(b, "pr"),
                text(b, "head")
            )
        }
        "unread_inbox" => format!("unread_inbox:{}", text(b, "seat")),
        "schedule_missed" => format!("schedule_missed:{}", text(b, "schedule")),
        "scheduler_stale" => "scheduler_stale".into(),
        "restart_hold" => format!("restart_hold:{}:{}", text(b, "host"), num(b, "hold")),
        "reboot_pending" => format!("reboot_pending:{}", text(b, "host")),
        "not_run_wait" => match text(b, "target") {
            "build" => {
                let who = match b["seat"].as_str() {
                    Some(seat) => seat.to_owned(),
                    None => seat_parts_key(&b["parts"]),
                };
                format!("not_run_wait:build:{who}:{}", text(b, "build_id"))
            }
            "run" => {
                let who = match b["seat"].as_str() {
                    Some(seat) => seat.to_owned(),
                    None => seat_parts_key(&b["parts"]),
                };
                format!("not_run_wait:run:{who}:{}", text(b, "run_id"))
            }
            "gate" => format!(
                "not_run_wait:gate:{}#{}:{}:{}",
                text(b, "repo"),
                num(b, "pr"),
                text(b, "head"),
                text(b, "main")
            ),
            other => format!("not_run_wait:{other}"),
        },
        "forge_aside" => format!("forge_aside:{}", text(b, "message")),
        "unbound_work" => format!(
            "unbound_work:{}#{}:{}",
            text(&b["task"], "repo"),
            num(&b["task"], "issue"),
            text(b, "role")
        ),
        "bound_after_task" => format!("bound_after_task:{}", seat_parts_key(&b["worker"])),
        "handover_open" => format!(
            "handover_open:{}:{}",
            seat_parts_key(&b["worker"]),
            num(b, "to")
        ),
        "round_end_owed" => format!(
            "round_end_owed:{}:{}",
            seat_parts_key(&b["worker"]),
            num(b, "binding")
        ),
        other => format!("other:{other}"),
    };
    short(raw)
}

/// Human-readable one-line title for an `evt.watcher.stall` body (before masking/cutting).
pub fn title(on: &str, b: &Value, repeat: bool) -> String {
    let prefix = if repeat { "stall still open" } else { "stall" };
    let detail = match text(b, "kind") {
        "nightly" => {
            let mut s = format!(
                "nightly {} {} {}",
                text(b, "repo"),
                text(b, "platform"),
                text(b, "problem")
            );
            if let Some(id) = b["build_id"].as_str() {
                s += &format!(", build {id}");
            }
            if let Some(reason) = b["refusal"].as_str() {
                s += &format!(": {reason}");
            }
            s
        }
        "missing_bridge" => {
            let host = text(b, "host");
            let seats = joined_list(&b["unserved_seats"]);
            if seats.is_empty() {
                format!("bridge {host} has no heartbeat")
            } else {
                format!("bridge {host} has no heartbeat (unserved: {seats})")
            }
        }
        "stale_bridge" => format!(
            "bridge {} heartbeat stale since {}",
            text(b, "host"),
            text(b, "last_heartbeat")
        ),
        "stuck_bridge" => {
            let state = if b["upgrading"] == true {
                "upgrading"
            } else {
                "draining"
            };
            format!(
                "bridge {}/{} stuck {state} since {}",
                text(b, "host"),
                text(b, "instance"),
                text(b, "since")
            )
        }
        "unreachable_builder" => format!("builder {} is unreachable", text(b, "builder")),
        "non_active_builder" => format!("builder {} is {}", text(b, "builder"), text(b, "state")),
        "builder_restarts" => format!("builder {} restarted repeatedly", text(b, "builder")),
        "shutdown_requeues" => {
            let n = b["build_ids"].as_array().map_or(0, Vec::len);
            format!(
                "builder {} requeued {n} build(s) after shutdown",
                text(b, "builder")
            )
        }
        "queued_build" => format!(
            "build {} queued on {} for {}s",
            text(b, "build_id"),
            text(b, "builder"),
            num(b, "elapsed_secs")
        ),
        "overdue_build" => format!(
            "build {} running on {} for {}s (limit {}s)",
            text(b, "build_id"),
            text(b, "builder"),
            num(b, "elapsed_secs"),
            num(b, "timeout_secs")
        ),
        "idle_priority_seat" => format!(
            "{} on {} idle on {} task {}#{} for {}s",
            text(b, "seat"),
            text(b, "host"),
            text(b, "priority"),
            text(&b["task"], "repo"),
            num(&b["task"], "issue"),
            num(b, "elapsed_secs")
        ),
        "dispatch_idle" => format!(
            "seat {} idle beside ready work since {}",
            text(b, "seat"),
            text(b, "since")
        ),
        "priority_activity_unknown" => format!(
            "{} on {} activity unknown on {} task {}#{}: {}",
            text(b, "seat"),
            text(b, "host"),
            text(b, "priority"),
            text(&b["task"], "repo"),
            num(&b["task"], "issue"),
            text(b, "reason")
        ),
        "priority_evidence_unavailable" => format!(
            "priority evidence unavailable for {}: {}",
            text(b, "reference"),
            text(b, "detail")
        ),
        "disk" => {
            let base = format!("{} disk {}", text(b, "host"), text(b, "level"));
            match (b["free_gb"].as_u64(), b["min_free_gb"].as_u64()) {
                (Some(free), Some(min)) => format!("{base} ({free} GB free, min {min} GB)"),
                (Some(free), None) => format!("{base} ({free} GB free)"),
                _ => base,
            }
        }
        "ready_stalled" => {
            let what = match text(b, "on") {
                "landing" => "landing",
                _ => "review",
            };
            format!(
                "{}#{} waiting on {what} since {}",
                text(b, "repo"),
                num(b, "pr"),
                text(b, "since")
            )
        }
        "unread_inbox" => match b["notes"].as_u64() {
            Some(notes) => format!(
                "{} has {notes} unread inbox note(s) since {}",
                text(b, "seat"),
                text(b, "since")
            ),
            None => format!(
                "{} has unread inbox since {}",
                text(b, "seat"),
                text(b, "since")
            ),
        },
        "schedule_missed" => format!(
            "schedule {} missed since {}",
            text(b, "schedule"),
            text(b, "since")
        ),
        "scheduler_stale" => match b["instance"].as_str() {
            Some(inst) => format!(
                "scheduler {inst} heartbeat stale since {}",
                text(b, "since")
            ),
            None => format!("no scheduler heartbeat since {}", text(b, "since")),
        },
        "restart_hold" => format!(
            "restart hold #{} on {} since {}",
            num(b, "hold"),
            text(b, "host"),
            text(b, "since")
        ),
        "reboot_pending" => format!(
            "host {} pending reboot since {}",
            text(b, "host"),
            text(b, "since")
        ),
        "not_run_wait" => match text(b, "target") {
            "build" => {
                let who = match b["seat"].as_str() {
                    Some(seat) => seat.to_owned(),
                    None => seat_parts_display(&b["parts"]),
                };
                format!(
                    "{who} waiting on not-run build {} since {}",
                    text(b, "build_id"),
                    text(b, "since")
                )
            }
            "run" => {
                let who = match b["seat"].as_str() {
                    Some(seat) => seat.to_owned(),
                    None => seat_parts_display(&b["parts"]),
                };
                format!(
                    "{who} waiting on not-run test run {} since {}",
                    text(b, "run_id"),
                    text(b, "since")
                )
            }
            "gate" => format!(
                "{}#{} gate not run ({}) since {}",
                text(b, "repo"),
                num(b, "pr"),
                joined_list(&b["platforms"]),
                text(b, "since")
            ),
            other => format!("not_run_wait {other} on {on}"),
        },
        "forge_aside" => format!(
            "forge record {} set aside since {}",
            text(b, "message"),
            text(b, "since")
        ),
        "unbound_work" => format!(
            "{}#{} waiting for {} worker since {}",
            text(&b["task"], "repo"),
            num(&b["task"], "issue"),
            text(b, "role"),
            text(b, "since")
        ),
        "bound_after_task" => format!(
            "{} still bound after task since {}",
            seat_parts_display(&b["worker"]),
            text(b, "since")
        ),
        "handover_open" => format!(
            "{} handover to {} (#{}) open since {}",
            seat_parts_display(&b["worker"]),
            text(b, "host"),
            num(b, "to"),
            text(b, "since")
        ),
        "round_end_owed" => format!(
            "{} round end owed on {} (binding #{}) since {}",
            seat_parts_display(&b["worker"]),
            text(b, "host"),
            num(b, "binding"),
            text(b, "since")
        ),
        other => format!("{other} on {on}"),
    };
    format!("{prefix}: {detail}")
}

fn joined_list(v: &Value) -> String {
    v.as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn durations_parse_all_v2_units() {
        assert_eq!(parse_duration("30s"), Some(30));
        assert_eq!(parse_duration("20m"), Some(1200));
        assert_eq!(parse_duration("1h"), Some(3600));
        assert_eq!(parse_duration("2d"), Some(172_800));
        assert_eq!(parse_duration(" 90 "), Some(90));
        assert_eq!(parse_duration("0s"), None);
        assert_eq!(parse_duration(""), None);
        assert_eq!(parse_duration("1w"), None);
    }

    #[test]
    fn rule_every_reads_disk_and_inbox_limits() {
        let rules = json!({
            "stall_limits": {
                "disk_alert_every": "45m",
                "controller_inbox_alert_every": "2h"
            }
        });
        assert_eq!(rule_every_secs(&rules, "disk"), Some(2700));
        assert_eq!(rule_every_secs(&rules, "unread_inbox"), Some(7200));
        assert_eq!(rule_every_secs(&rules, "ready_stalled"), None);
        assert_eq!(rule_every_secs(&json!({}), "disk"), None);
    }

    #[test]
    fn reminder_ids_are_deterministic_and_valid() {
        let a = reminder_id("tick-watch-1", "disk:host-a:critical");
        let b = reminder_id("tick-watch-1", "disk:host-a:critical");
        let c = reminder_id("tick-watch-2", "disk:host-a:critical");
        let d = reminder_id("tick-watch-1", "disk:host-b:critical");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
        assert!(a.len() <= 160);
        assert!(
            a.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        );
    }

    #[test]
    fn stall_keys_group_repeats_and_distinguish_targets() {
        let a = json!({
            "kind": "ready_stalled", "repo": "hgl-ai", "pr": 2410,
            "head": "1f0d3c4b5a69788796a5b4c3d2e1f00112233445",
            "since": "20261218T200000Z", "limit": { "name": "ready_stalled", "seconds": 900 }
        });
        let b = json!({
            "kind": "ready_stalled", "repo": "hgl-ai", "pr": 2410,
            "head": "1f0d3c4b5a69788796a5b4c3d2e1f00112233445",
            "since": "20261218T164000Z", "limit": { "name": "ready_stalled", "seconds": 900 }
        });
        let landing = json!({
            "kind": "ready_stalled", "repo": "hgl-ai", "pr": 2410,
            "head": "1f0d3c4b5a69788796a5b4c3d2e1f00112233445",
            "on": "landing", "since": "20261218T203000Z",
            "limit": { "name": "operator_silent", "seconds": 1200 }
        });
        assert_eq!(key(&a), key(&b));
        assert_ne!(key(&a), key(&landing));
        let disk_low = json!({ "kind": "disk", "host": "host-a", "level": "low" });
        let disk_crit = json!({ "kind": "disk", "host": "host-a", "level": "critical" });
        assert_ne!(key(&disk_low), key(&disk_crit));
    }

    #[test]
    fn ledger_fit_drops_oldest_active_stalls() {
        let start: Time = "2026-12-18T00:00:00Z".parse().unwrap();
        let mut ledger = Ledger::default();
        for n in 0..20_i64 {
            let at = start + chrono::Duration::minutes(n);
            ledger.active.insert(
                format!("k-{n:02}"),
                ActiveStall {
                    event_id: format!("e-{n}"),
                    body: json!({
                        "kind": "disk",
                        "host": "h",
                        "level": "critical",
                        "pad": "x".repeat(500),
                    }),
                    about: None,
                    first_seen: at,
                    last_seen: at,
                    seen_in_cycle: true,
                    pushed: 1,
                    last_pushed: at,
                    next_push: at + chrono::Duration::hours(1),
                },
            );
        }
        ledger.fit(4000);
        assert!(bytes(&ledger) <= 4000);
        assert!(!ledger.active.contains_key("k-00"));
        assert!(ledger.active.contains_key("k-19"));
    }
}
