//! All watcher checks beyond `fleet_health` and `disk`:
//! - `ready_stalled` (v2 `routing/watchdog.rs` and `coord/operator.rs`)
//! - `not_run_wait` (`build`, `run`, `gate`; #3729, #3733)
//! - `scheduler_stale` and `schedule_missed` (v2 `timer/engine.rs` and `install/doctor.rs`)
//! - `restart_hold`, `reboot_pending`, `forge_aside`
//! - `unread_inbox` (v2 `tasks.rs::inbox_watch`)
//! - `dispatch_idle` (v2 `coord/idle.rs` and `coord/repo_idle.rs`)
//! - `unbound_work`, `bound_after_task`, `handover_open`, `round_end_owed` (#2445)
//! - `buildwatch` candidate filter (v2 `buildwatch.rs`)

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_kit::About;
use hgl_ai_kit::clock::{parse_stamp, utc_stamp};
use hgl_ai_kit::hub::{is_head, is_id, is_repo, is_seat};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::fleet_health::HostRecord;
use crate::rules::{Limits, Rules, ScheduleKind, TaskRef};
use crate::stall::{Stall, limit_secs, single_line};

/// Parse either a compact stamp (`YYYYMMDDTHHMMSSZ`) or RFC 3339 (`2026-12-15T08:40:02Z`).
pub fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    parse_stamp(s).or_else(|| {
        DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|dt| dt.with_timezone(&Utc))
    })
}

/// First-seen timestamp store for conditions whose source document has no timestamp.
pub type FirstSeen = BTreeMap<String, String>;

fn track_since(first_seen: &mut FirstSeen, key: &str, now: DateTime<Utc>) -> DateTime<Utc> {
    let stamp = first_seen
        .entry(key.to_owned())
        .or_insert_with(|| utc_stamp(now));
    parse_stamp(stamp).unwrap_or(now)
}

/// Canonical string key for a `seat-parts.v1` JSON object.
pub fn parts_key(parts: &Value) -> Option<String> {
    serde_json::from_value::<hgl_ai_kit::hub::Seat>(parts.clone())
        .ok()?
        .key()
        .ok()
}

/// Extract a task `{ repo, issue }` from `parts` when it is a worker or topic.
fn task_from_parts(parts: &Value) -> Option<Value> {
    match parts["kind"].as_str()? {
        "worker" | "topic" => Some(json!({
            "repo": parts["repo"].as_str()?,
            "issue": parts["issue"].as_u64()?,
        })),
        _ => None,
    }
}

fn review_since(pr: &Value, task: &Value, head: &str, in_flight: bool) -> Option<DateTime<Utc>> {
    if let Some(waits) = task["open_waits"].as_array() {
        return waits.iter().find(|wait| wait["on"] == "review")?["since"]
            .as_str()
            .and_then(parse_stamp);
    }
    for wait in [&pr["waits"], &task["waits"]] {
        if wait["on"] == "review" {
            return wait["since"].as_str().and_then(parse_stamp);
        }
    }
    let ready = &pr["unread_ready"];
    if !in_flight && ready["head"] == head {
        return ready["at"].as_str().and_then(parse_stamp);
    }
    None
}

fn landing_wait_reason(pr: &Value, task: &Value) -> Option<&'static str> {
    let waits = task["open_waits"]
        .as_array()
        .map_or_else(|| std::slice::from_ref(&task["waits"]), Vec::as_slice);
    let wait = |on: &str| {
        waits.iter().any(|wait| wait["on"] == on)
            || (task["open_waits"].is_null() && task["state"]["for"] == on)
    };
    let author_due = |wait: &Value, on: &Value| {
        on == "turn" && matches!(wait["detail"].as_str(), Some("assign" | "sendback"))
    };
    if pr["waits"]["on"] == "gate" || wait("gate") {
        Some("the landing gate")
    } else if wait("queue") || pr["waits"]["queue"]["place"].is_number() {
        Some("the landing queue")
    } else if matches!(task["state"]["name"].as_str(), Some("CODING" | "FIXING"))
        || waits.iter().any(|wait| author_due(wait, &wait["on"]))
        || (task["open_waits"].is_null() && author_due(&task["state"], &task["state"]["for"]))
        || task["pending"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["in_flight"] == true))
    {
        Some("the author's turn")
    } else if task["state"]["name"] == "LANDING" {
        Some("landing")
    } else {
        None
    }
}

// The task can keep the same review timestamp after a concurrent gate clears.
const REVIEW_GATE_PREFIX: &str = "ready-review-gate:";

/// Check current review and landing waits against the live rules.
pub fn check_ready_stalled<'a>(
    prs: impl IntoIterator<Item = &'a Value>,
    tasks: &[Value],
    rules: &Rules,
    limits: &Limits,
    now: DateTime<Utc>,
    first_seen: &mut FirstSeen,
) -> Vec<Stall> {
    let tasks: BTreeMap<_, _> = tasks
        .iter()
        .filter(|task| task["closed_at"].is_null() && task["landed"].is_null())
        .filter_map(|task| {
            let repo = task["repo"].as_str()?;
            let number = task["pr"]["number"].as_u64()?;
            let head = task["pr"]["head"].as_str()?;
            Some(((repo, number, head), task))
        })
        .collect();
    let mut stalls = Vec::new();
    let mut review_gate_keys = BTreeSet::new();
    for pr in prs {
        if pr["draft"].as_bool() == Some(true) {
            continue;
        }
        let (Some(repo), Some(number), Some(head)) = (
            pr["repo"].as_str(),
            pr["number"].as_u64(),
            pr["head"].as_str(),
        ) else {
            continue;
        };
        if !is_repo(repo) || number == 0 || !is_head(head) {
            continue;
        }
        let about = Some(About {
            repo: Some(repo.to_owned()),
            pr: Some(number),
            head: Some(head.to_owned()),
            ..About::default()
        });
        let waits_on = pr["waits"]["on"].as_str();
        let issue = pr["task"]["issue"].as_u64();
        let task = tasks
            .get(&(repo, number, head))
            .copied()
            .filter(|task| issue.is_none() || task["issue"].as_u64() == issue)
            .unwrap_or(&Value::Null);
        let reason = landing_wait_reason(pr, task);
        let operator_limit = limits
            .operator_silent
            .map(|limit| ("operator_silent", limit));
        let landing_limit = if let Some(review) = rules.lander.review_wait(repo)
            && reason.is_some()
            && Some(review) > limits.operator_silent
        {
            Some(("review_wait", review))
        } else {
            operator_limit
        };
        let review_limit = if reason.is_some() {
            landing_limit
        } else {
            limits.ready_stalled.map(|limit| ("ready_stalled", limit))
        };
        let task_gate = task["open_waits"]
            .as_array()
            .and_then(|waits| waits.iter().find(|wait| wait["on"] == "gate"));
        let review = review_since(pr, task, head, reason.is_some()).and_then(|since| {
            if task["open_waits"].is_null() {
                return Some((since, since));
            }
            let key = format!(
                "{REVIEW_GATE_PREFIX}{repo}#{number}:{head}:{}",
                utc_stamp(since)
            );
            review_gate_keys.insert(key.clone());
            if task_gate.is_some() {
                first_seen.insert(key, "gate".to_owned());
                return None;
            }
            let budget_start = first_seen.get_mut(&key).map_or(since, |stamp| {
                if stamp == "gate" {
                    *stamp = utc_stamp(now);
                }
                parse_stamp(stamp).unwrap_or(now).max(since)
            });
            Some((since, budget_start))
        });
        if let Some((name, limit)) = review_limit
            && let Some((since, budget_start)) = review
            && now - budget_start >= limit
        {
            let stamp = utc_stamp(since);
            let body = json!({
                "kind": "ready_stalled",
                "repo": repo,
                "pr": number,
                "head": head,
                "since": stamp,
                "limit": limit_secs(name, limit),
            });
            let summary = format!(
                "PR {repo}#{number} at {} waiting on review since {stamp}",
                &head[..8]
            );
            stalls.push(Stall::simple(
                format!("ready-stalled:{repo}#{number}:{head}:review"),
                about.clone(),
                body,
                summary,
            ));
        }
        let landing_wait = task_gate
            .or_else(|| matches!(waits_on, Some("landing" | "gate")).then_some(&pr["waits"]));
        if let Some((name, limit)) = landing_limit
            && let Some(since) = landing_wait
                .and_then(|wait| wait["since"].as_str())
                .and_then(parse_stamp)
            && now - since >= limit
        {
            let stamp = utc_stamp(since);
            let body = json!({
                "kind": "ready_stalled",
                "repo": repo,
                "pr": number,
                "head": head,
                "on": "landing",
                "since": stamp,
                "limit": limit_secs(name, limit),
            });
            let wait_for = reason.unwrap_or("landing");
            let summary = format!(
                "PR {repo}#{number} at {} waiting on {wait_for} since {stamp}",
                &head[..8]
            );
            stalls.push(Stall::simple(
                format!("ready-stalled:{repo}#{number}:{head}:landing"),
                about,
                body,
                summary,
            ));
        }
    }
    first_seen
        .retain(|key, _| !key.starts_with(REVIEW_GATE_PREFIX) || review_gate_keys.contains(key));
    stalls
}

/// Check `doc.state.seat.*` (`build`, `run`) and `doc.state.pr.*` (`gate`) for `not_run_wait`.
pub fn check_not_run_wait(
    seats: &[Value],
    prs: &[Value],
    limits: &Limits,
    now: DateTime<Utc>,
) -> Vec<Stall> {
    let Some(limit) = limits.not_run_wait else {
        return Vec::new();
    };
    let mut stalls = Vec::new();
    for seat in seats {
        let Some(waits) = seat.get("waits").filter(|w| w.is_object()) else {
            continue;
        };
        if waits["result"].as_str() != Some("not-run") {
            continue;
        }
        let Some(since_str) = waits["since"].as_str() else {
            continue;
        };
        let Some(since) = parse_stamp(since_str) else {
            continue;
        };
        if now - since < limit {
            continue;
        }
        let parts = seat.get("parts").filter(|p| p.is_object());
        let name = seat["seat"].as_str();
        let (seat_id, task) = match (parts, name) {
            (Some(p), None) => {
                let Some(k) = parts_key(p) else { continue };
                let task = seat
                    .get("task")
                    .filter(|t| t.is_object())
                    .cloned()
                    .or_else(|| task_from_parts(p));
                (k, task)
            }
            (None, Some(s)) if is_seat(s) => {
                let task = seat.get("task").filter(|t| t.is_object()).cloned();
                (s.to_owned(), task)
            }
            _ => continue,
        };
        let about = task.as_ref().and_then(|t| {
            Some(About {
                repo: Some(t["repo"].as_str()?.to_owned()),
                issue: Some(t["issue"].as_u64()?),
                ..About::default()
            })
        });
        // The event's target and id field, and the word for a person.
        let (target, field, work) = match waits["on"].as_str() {
            Some("build") => ("build", "build_id", "build"),
            Some("test") => ("run", "run_id", "test"),
            _ => continue,
        };
        let Some(id) = waits[field].as_str() else {
            continue;
        };
        let mut body = json!({
            "kind": "not_run_wait",
            "since": since_str,
            "limit": limit_secs("not_run_wait", limit),
            "target": target,
        });
        body[field] = json!(id);
        if let Some(p) = parts {
            body["parts"] = p.clone();
        } else if let Some(s) = name {
            body["seat"] = json!(s);
        }
        if let Some(t) = task {
            body["task"] = t;
        }
        stalls.push(Stall::simple(
            format!("not-run-wait:{target}:{seat_id}:{id}:{since_str}"),
            about,
            body,
            format!("seat {seat_id} waiting on not-run {work} {id}"),
        ));
    }
    // Gate not-run waits from `doc.state.pr.*` (`waits.on == "gate"`, never `gate_held`).
    for pr in prs {
        let Some(waits) = pr.get("waits").filter(|w| w.is_object()) else {
            continue;
        };
        if waits["on"].as_str() != Some("gate") || waits["result"].as_str() != Some("not-run") {
            continue;
        }
        let (Some(repo), Some(number), Some(head), Some(main), Some(since_str)) = (
            pr["repo"].as_str(),
            pr["number"].as_u64(),
            pr["head"].as_str(),
            waits["main"].as_str(),
            waits["since"].as_str(),
        ) else {
            continue;
        };
        let Some(since) = parse_stamp(since_str) else {
            continue;
        };
        if now - since < limit {
            continue;
        }
        let Some(items) = waits["platforms"].as_array() else {
            continue;
        };
        let mut platforms = Vec::new();
        let mut ids = Vec::new();
        for item in items {
            if let (Some(p), Some(id)) = (item["platform"].as_str(), item["id"].as_str()) {
                platforms.push(p.to_owned());
                ids.push(id.to_owned());
            }
        }
        if platforms.is_empty() || ids.is_empty() {
            continue;
        }
        let mut body = json!({
            "kind": "not_run_wait",
            "repo": repo,
            "pr": number,
            "head": head,
            "main": main,
            "platforms": platforms,
            "ids": ids,
            "since": since_str,
            "limit": limit_secs("not_run_wait", limit),
            "target": "gate",
        });
        if let Some(t) = pr.get("task").filter(|t| t.is_object()) {
            body["task"] = t.clone();
        }
        let about = Some(About {
            repo: Some(repo.to_owned()),
            pr: Some(number),
            head: Some(head.to_owned()),
            ..About::default()
        });
        let summary = format!(
            "PR {repo}#{number} gate on {} not run ({})",
            &main[..8],
            platforms.join(", ")
        );
        stalls.push(Stall {
            key: format!("not-run-wait:gate:{repo}#{number}:{head}:{main}"),
            gate_ids: ids,
            repeat_every: None,
            level_tag: None,
            about,
            body,
            summary,
        });
    }
    stalls
}

/// What the incident keys of `scheduler_stale` start with.
pub(crate) const SCHEDULER_STALE: &str = "scheduler-stale:";
/// The incident, and the first-seen key, of no heartbeat at all.
pub(crate) const SCHEDULER_MISSING: &str = "scheduler-stale:missing";

/// Check `doc.scheduler.heartbeat` for `scheduler_stale`. A scheduler that never wrote one,
/// as on a new hub, has the same limit to start in, from when it was first missed.
pub fn check_scheduler_stale(
    heartbeat: Option<&Value>,
    limits: &Limits,
    now: DateTime<Utc>,
    first_seen: &mut FirstSeen,
) -> Option<Stall> {
    let limit = limits.scheduler_stale?;
    let Some(hb) = heartbeat else {
        let since = track_since(first_seen, SCHEDULER_MISSING, now);
        if now - since <= limit {
            return None;
        }
        let stamp = utc_stamp(since);
        let body = json!({
            "kind": "scheduler_stale",
            "instance": Value::Null,
            "lease": Value::Null,
            "last_heartbeat": Value::Null,
            "since": stamp,
            "limit": limit_secs("scheduler_stale", limit),
        });
        return Some(Stall::simple(
            SCHEDULER_MISSING.to_owned(),
            None,
            body,
            "no scheduler heartbeat recorded".into(),
        ));
    };
    first_seen.remove(SCHEDULER_MISSING);
    let (Some(instance), Some(lease), Some(at_str)) = (
        hb["instance"].as_str(),
        hb["lease"].as_u64(),
        hb["at"].as_str(),
    ) else {
        return None;
    };
    let at = parse_stamp(at_str)?;
    if now - at <= limit {
        return None;
    }
    let body = json!({
        "kind": "scheduler_stale",
        "instance": single_line(instance, 128),
        "lease": lease,
        "last_heartbeat": at_str,
        "since": at_str,
        "limit": limit_secs("scheduler_stale", limit),
    });
    let age = (now - at).num_seconds().max(0);
    let summary =
        format!("scheduler heartbeat stale ({age}s old, last on {instance}, lease {lease})");
    Some(Stall::simple(
        format!("{SCHEDULER_STALE}{}:{lease}", single_line(instance, 100)),
        None,
        body,
        summary,
    ))
}

/// Earliest due slot strictly after `after` for a schedule definition.
pub fn next_slot_after(kind: &ScheduleKind, after: i64) -> Option<i64> {
    match kind {
        ScheduleKind::Every { period, offset } => {
            if *period <= 0 {
                return None;
            }
            let p = *period;
            let off = offset.rem_euclid(p);
            let shifted = after.checked_sub(off)?;
            let step = shifted.div_euclid(p).checked_add(1)?;
            step.checked_mul(p)?.checked_add(off)
        }
        ScheduleKind::At { at } => (*at > after).then_some(*at),
        ScheduleKind::Cron { .. } | ScheduleKind::Window { .. } => None,
    }
}

/// Check `doc.rules.schedules` against recorded tick times for `schedule_missed`.
pub fn check_schedules_missed(
    rules: &Rules,
    limits: &Limits,
    last_ticks: &BTreeMap<String, String>,
    now: DateTime<Utc>,
) -> Vec<Stall> {
    let Some(limit) = limits.schedule_missed else {
        return Vec::new();
    };
    let mut stalls = Vec::new();
    for (name, def) in &rules.schedules {
        let base = last_ticks
            .get(name)
            .and_then(|s| parse_stamp(s))
            .or_else(|| parse_stamp(&def.at));
        let Some(base) = base else {
            continue;
        };
        let Some(due_secs) = next_slot_after(&def.spec.schedule, base.timestamp()) else {
            continue;
        };
        let Some(due) = DateTime::from_timestamp(due_secs, 0) else {
            continue;
        };
        if now - due >= limit {
            let stamp = utc_stamp(due);
            let body = json!({
                "kind": "schedule_missed",
                "schedule": name,
                "since": stamp,
                "limit": limit_secs("schedule_missed", limit),
            });
            let summary = format!("schedule {name} missed slot due at {stamp}");
            stalls.push(Stall::simple(
                format!("schedule-missed:{name}:{stamp}"),
                None,
                body,
                summary,
            ));
        }
    }
    stalls
}

/// Pure schedule state and heartbeat builder moved from v2 (`crates/proto/src/timer/engine.rs`
/// and `crates/install/src/doctor.rs::scheduler_check_at`).
pub mod scheduler_logic {
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ScheduleState {
        pub name: String,
        pub next: Option<i64>,
    }

    impl ScheduleState {
        pub fn is_overdue(&self, now: i64) -> bool {
            self.next.is_some_and(|n| n <= now)
        }

        pub fn is_armed(&self, now: i64) -> bool {
            self.next.is_some_and(|n| n > now)
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Hb {
        pub instance: String,
        pub lease: u64,
        pub at: i64,
        pub schedules: u64,
        pub armed: u64,
        pub overdue: u64,
    }

    pub fn build_hb(instance: &str, lease: u64, now: i64, states: &[ScheduleState]) -> Hb {
        let armed = states.iter().filter(|s| s.is_armed(now)).count() as u64;
        let overdue = states.iter().filter(|s| s.is_overdue(now)).count() as u64;
        Hb {
            instance: instance.to_owned(),
            lease,
            at: now,
            schedules: states.len() as u64,
            armed,
            overdue,
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum SchedulerCheck {
        Missing {
            schedules: usize,
        },
        Stale {
            age: i64,
            instance: String,
            lease: u64,
        },
        Overdue {
            instance: String,
            overdue: Vec<String>,
        },
        Ok {
            instance: String,
            lease: u64,
            armed: usize,
        },
    }

    pub fn scheduler_check_at(
        hb: Option<&Hb>,
        schedules: &[ScheduleState],
        now: i64,
        stale_limit_secs: i64,
    ) -> SchedulerCheck {
        let Some(hb) = hb else {
            return SchedulerCheck::Missing {
                schedules: schedules.len(),
            };
        };
        let age = (now - hb.at).max(0);
        if age > stale_limit_secs {
            return SchedulerCheck::Stale {
                age,
                instance: hb.instance.clone(),
                lease: hb.lease,
            };
        }
        let overdue: Vec<String> = schedules
            .iter()
            .filter(|s| s.is_overdue(now))
            .map(|s| s.name.clone())
            .collect();
        if !overdue.is_empty() {
            return SchedulerCheck::Overdue {
                instance: hb.instance.clone(),
                overdue,
            };
        }
        let armed = schedules.iter().filter(|s| s.is_armed(now)).count();
        SchedulerCheck::Ok {
            instance: hb.instance.clone(),
            lease: hb.lease,
            armed,
        }
    }
}

/// Check `restart_hold` (from `doc.rules.dispatch_hold`) and `reboot_pending`
/// (from `doc.state.host.*`).
pub fn check_restart_and_reboot(
    rules: &Rules,
    hosts: &[Value],
    limits: &Limits,
    now: DateTime<Utc>,
    first_seen: &mut FirstSeen,
) -> Vec<Stall> {
    let mut stalls = Vec::new();
    if let Some(limit) = limits.restart_hold {
        for h in &rules.dispatch_hold.holds {
            if !h.restart {
                continue;
            }
            let (Some(host), Some(at)) = (h.host.as_deref(), parse_stamp(&h.at)) else {
                continue;
            };
            if now - at >= limit {
                let body = json!({
                    "kind": "restart_hold",
                    "host": host,
                    "hold": h.id,
                    "since": h.at,
                    "limit": limit_secs("restart_hold", limit),
                });
                let summary = format!("restart hold #{} on {host} since {}", h.id, h.at);
                stalls.push(Stall::simple(
                    format!("restart-hold:{host}:{}", h.id),
                    None,
                    body,
                    summary,
                ));
            }
        }
    }
    let mut active_reboot_keys = BTreeSet::new();
    if let Some(limit) = limits.reboot_pending {
        for doc in hosts {
            let (Some(host), Some(drain)) = (doc["host"].as_str(), doc.get("drain")) else {
                continue;
            };
            if drain["outcome"].as_str() != Some("stopped") {
                continue;
            }
            let Some(drain_boot) = drain["boot"].as_str() else {
                continue;
            };
            // Only pending while the host is still on the same boot (or boot is not newer).
            if doc["boot"].as_str().is_some_and(|b| b != drain_boot) {
                continue;
            }
            let key = format!("reboot-pending:{host}:{drain_boot}");
            active_reboot_keys.insert(key.clone());
            let hold_id = drain["hold"].as_u64();
            let since = hold_id
                .and_then(|id| {
                    rules
                        .dispatch_hold
                        .holds
                        .iter()
                        .find(|h| h.id == id)
                        .and_then(|h| parse_stamp(&h.at))
                })
                .or_else(|| {
                    doc["bridge"]["draining_since"]
                        .as_str()
                        .and_then(parse_stamp)
                })
                .or_else(|| doc["updated_at"].as_str().and_then(parse_stamp))
                .unwrap_or_else(|| track_since(first_seen, &key, now));
            if now - since >= limit {
                let stamp = utc_stamp(since);
                let body = json!({
                    "kind": "reboot_pending",
                    "host": host,
                    "boot": drain_boot,
                    "since": stamp,
                    "limit": limit_secs("reboot_pending", limit),
                });
                let summary =
                    format!("host {host} stopped for reboot (boot {drain_boot}) since {stamp}");
                stalls.push(Stall::simple(key, None, body, summary));
            }
        }
    }
    first_seen.retain(|k, _| !k.starts_with("reboot-pending:") || active_reboot_keys.contains(k));
    stalls
}

/// Check `doc.state.unit.forge` (all joined parts) for `forge_aside`.
pub fn check_forge_aside(
    forge_unit: Option<&Value>,
    limits: &Limits,
    now: DateTime<Utc>,
    first_seen: &mut FirstSeen,
) -> Vec<Stall> {
    let Some(limit) = limits.forge_aside else {
        return Vec::new();
    };
    let Some(unit) = forge_unit else {
        first_seen.retain(|k, _| !k.starts_with("forge-aside:"));
        return Vec::new();
    };
    let overrides = unit["overrides"].as_array();
    let aside = unit["aside"].as_array();
    let mut stalls = Vec::new();
    let mut active_keys = BTreeSet::new();
    for item in aside.into_iter().flatten() {
        let Some(msg_id) = item["message"]["env"]["id"].as_str() else {
            continue;
        };
        if !is_id(msg_id) {
            continue;
        }
        let key = format!("forge-aside:{msg_id}");
        active_keys.insert(key.clone());
        let skip_req = item["skip"].as_str();
        let since_seq = item["since"]["seq"].as_u64();
        let override_time = overrides.and_then(|list| {
            list.iter().rev().find_map(|o| {
                let matched = skip_req.is_some_and(|req| o["request"].as_str() == Some(req))
                    || since_seq.is_some_and(|seq| o["place"]["seq"].as_u64() == Some(seq));
                matched
                    .then(|| o["time"].as_str().and_then(parse_stamp))
                    .flatten()
            })
        });
        let since = override_time
            .or_else(|| {
                item["message"]["env"]["time"]
                    .as_str()
                    .and_then(parse_stamp)
            })
            .unwrap_or_else(|| track_since(first_seen, &key, now));
        if now - since >= limit {
            let stamp = utc_stamp(since);
            let about: Option<About> = item["message"]["env"]
                .get("about")
                .and_then(|a| serde_json::from_value(a.clone()).ok());
            let body = json!({
                "kind": "forge_aside",
                "message": msg_id,
                "since": stamp,
                "limit": limit_secs("forge_aside", limit),
            });
            let summary = format!("forge message {msg_id} set aside since {stamp}");
            stalls.push(Stall::simple(key, about, body, summary));
        }
    }
    first_seen.retain(|k, _| !k.starts_with("forge-aside:") || active_keys.contains(k));
    stalls
}

/// Check `doc.state.seat.*` and `doc.state.task.*` for `unread_inbox`.
pub fn check_unread_inbox(
    seats: &[Value],
    tasks: &[Value],
    rules: &Rules,
    limits: &Limits,
    now: DateTime<Utc>,
) -> Vec<Stall> {
    let Some(limit) = limits.controller_inbox_overdue else {
        return Vec::new();
    };
    let controller = rules.controller_name();
    let mut stalls = Vec::new();
    let mut reported_seats = BTreeSet::new();
    for seat in seats {
        let seat_name = seat["seat"].as_str().or_else(|| {
            (seat["parts"]["kind"].as_str() == Some("control"))
                .then(|| seat["parts"]["name"].as_str())
                .flatten()
        });
        let Some(name) = seat_name.filter(|s| is_seat(s)) else {
            continue;
        };
        let host = seat["host"].as_str().unwrap_or("");
        if seat["held"].is_object()
            || (!host.is_empty()
                && rules
                    .dispatch_hold
                    .holding(host, name, controller)
                    .is_some())
        {
            continue;
        }
        // Condition 1: seat explicitly waiting on its own inbox/seat.
        if seat["state"].as_str() == Some("waiting")
            && seat["waits"]["on"].as_str() == Some("seat")
            && let Some(since) = seat["waits"]["since"].as_str().and_then(parse_stamp)
            && now - since >= limit
        {
            let stamp = utc_stamp(since);
            let body = json!({
                "kind": "unread_inbox",
                "seat": name,
                "notes": 1,
                "since": stamp,
                "limit": limit_secs("controller_inbox_overdue", limit),
            });
            reported_seats.insert(name.to_owned());
            stalls.push(Stall {
                key: format!("unread-inbox:{name}"),
                gate_ids: Vec::new(),
                repeat_every: limits.controller_inbox_alert_every,
                level_tag: None,
                about: None,
                body,
                summary: format!("seat {name} inbox unread since {stamp}"),
            });
            continue;
        }
        // Condition 2: controller with no active turn and unread notes in `doc.state.task.*`.
        if seat["role"].as_str() == Some("controller") && seat["turn"].is_null() {
            let last_end = seat["activity"]["last_turn_ended_at"]
                .as_str()
                .and_then(parse_stamp);
            let mut oldest: Option<DateTime<Utc>> = None;
            let mut count: u64 = 0;
            for task in tasks {
                if task["closed_at"].is_string() {
                    continue;
                }
                let Some(entry) = task["seats"].get(name) else {
                    continue;
                };
                if entry["recipient"].as_str() != Some(name) {
                    continue;
                }
                let Some(at) = entry["at"].as_str().and_then(parse_stamp) else {
                    continue;
                };
                if last_end.is_some_and(|end| end >= at) {
                    continue;
                }
                count += 1;
                oldest = Some(oldest.map_or(at, |prev| prev.min(at)));
            }
            if let Some(since) = oldest
                && now - since >= limit
                && !reported_seats.contains(name)
            {
                let stamp = utc_stamp(since);
                let body = json!({
                    "kind": "unread_inbox",
                    "seat": name,
                    "notes": count.max(1),
                    "since": stamp,
                    "limit": limit_secs("controller_inbox_overdue", limit),
                });
                reported_seats.insert(name.to_owned());
                stalls.push(Stall {
                    key: format!("unread-inbox:{name}"),
                    gate_ids: Vec::new(),
                    repeat_every: limits.controller_inbox_alert_every,
                    level_tag: None,
                    about: None,
                    body,
                    summary: format!("seat {name} has {count} unread note(s) since {stamp}"),
                });
            }
        }
    }
    stalls
}

/// A round can depend on a seat only while its push is overdue and the
/// task carries no worker of its own.
pub(crate) fn overdue_push(task: &Value, now: DateTime<Utc>, limit: TimeDelta) -> Option<&str> {
    if task["closed_at"].is_string()
        || task["landed"].is_object()
        || task["state"]["name"] != "WAITING"
        || task["state"]["for"] != "push"
    {
        return None;
    }
    let stamp = task["state"]["since"].as_str()?;
    (now - parse_stamp(stamp)? >= limit).then_some(stamp)
}

/// Check the four v3 worker stalls (#2445):
/// `unbound_work`, `bound_after_task`, `handover_open`, `round_end_owed`.
pub fn check_v3_workers(
    tasks: &[Value],
    seats: &[Value],
    rules: &Rules,
    limits: &Limits,
    now: DateTime<Utc>,
    first_seen: &mut FirstSeen,
) -> Vec<Stall> {
    check_workers_scoped(tasks, seats, rules, limits, now, first_seen, |_| true)
}

// A capacity decision or a missing seat requires complete evidence. Positive
// observations such as a task's inline binding need no such inference.
pub(crate) fn check_workers_scoped(
    tasks: &[Value],
    seats: &[Value],
    rules: &Rules,
    limits: &Limits,
    now: DateTime<Utc>,
    first_seen: &mut FirstSeen,
    known: impl Fn(&str) -> bool,
) -> Vec<Stall> {
    let mut stalls = Vec::new();
    let task_by_key: BTreeMap<(String, u64), &Value> = tasks
        .iter()
        .filter_map(|t| Some(((t["repo"].as_str()?.to_owned(), t["issue"].as_u64()?), t)))
        .collect();
    let seat_by_parts: BTreeMap<String, &Value> = seats
        .iter()
        .filter_map(|s| Some((parts_key(s.get("parts")?)?, s)))
        .collect();

    // Count tasks in hand (N) and active workers per account/model.
    let mut tasks_in_hand: u64 = 0;
    let mut open_by_repo: BTreeMap<String, u32> = BTreeMap::new();
    for t in tasks {
        if t["closed_at"].is_string() || t["landed"].is_object() {
            continue;
        }
        let has_worker = t["workers"].as_array().is_some_and(|w| {
            w.iter()
                .any(|x| x["worker"]["role"].as_str() != Some("pin"))
        });
        let has_slot = t["slot"].is_object();
        let waiting_owner = t["state"]["name"].as_str() == Some("WAITING")
            && t["state"]["for"].as_str() == Some("owner");
        if (has_worker || has_slot) && !waiting_owner {
            tasks_in_hand += 1;
        }
        if (has_worker || has_slot)
            && let Some(repo) = t["repo"].as_str()
        {
            *open_by_repo.entry(repo.to_owned()).or_insert(0) += 1;
        }
    }
    let mut account_used: BTreeMap<String, u64> = BTreeMap::new();
    let mut model_used: BTreeMap<(String, String), u64> = BTreeMap::new();
    for s in &rules.seat {
        if let Some(acc) = &s.account {
            *account_used.entry(acc.clone()).or_insert(0) += 1;
            if let Some(model) = &s.model {
                *model_used.entry((acc.clone(), model.clone())).or_insert(0) += 1;
            }
        }
    }
    for s in seats {
        if s["parts"]["kind"].as_str() != Some("worker") {
            continue;
        }
        if matches!(s["state"].as_str(), Some("cleared" | "released")) {
            continue;
        }
        if let Some(acc) = s["binding"]["account"].as_str() {
            *account_used.entry(acc.to_owned()).or_insert(0) += 1;
            if let Some(model) = s["binding"]["model"].as_str() {
                *model_used
                    .entry((acc.to_owned(), model.to_owned()))
                    .or_insert(0) += 1;
            }
        }
    }
    let account_has_room = |acc: &str, model: Option<&str>| -> bool {
        let Some(rule) = rules.accounts.get(acc) else {
            return false;
        };
        if let Some(cap) = rule.workers
            && account_used.get(acc).copied().unwrap_or(0) >= cap
        {
            return false;
        }
        if let Some(m) = model
            && let Some(ml) = rule.models.get(m)
            && model_used
                .get(&(acc.to_owned(), m.to_owned()))
                .copied()
                .unwrap_or(0)
                >= ml.workers
        {
            return false;
        }
        true
    };
    let role_has_room = |role: &str| -> bool {
        let rows: Vec<_> = rules.mix.iter().filter(|r| r.role == role).collect();
        if rows.is_empty() {
            if rules.accounts.is_empty() {
                return true;
            }
            return rules.accounts.keys().any(|a| account_has_room(a, None));
        }
        rows.iter().any(|r| {
            r.models.iter().any(|offer| {
                offer
                    .accounts
                    .iter()
                    .any(|acc| account_has_room(acc, Some(&offer.model)))
            })
        })
    };

    let mut active_v3_keys = BTreeSet::new();

    // 1. unbound_work
    if let Some(limit) = limits.unbound_work {
        let n_has_room = rules.tasks_in_hand.is_some_and(|cap| tasks_in_hand < cap);
        for t in tasks {
            if t["closed_at"].is_string() || t["landed"].is_object() {
                continue;
            }
            let (Some(repo), Some(issue)) = (t["repo"].as_str(), t["issue"].as_u64()) else {
                continue;
            };
            let task_ref = TaskRef {
                repo: repo.to_owned(),
                issue,
            };
            let workers = t["workers"].as_array();
            let has_role = |prefix: &str| {
                workers.is_some_and(|ws| {
                    ws.iter().any(|w| {
                        w["worker"]["role"]
                            .as_str()
                            .is_some_and(|r| r == prefix || r.starts_with(&format!("{prefix}-")))
                    })
                })
            };
            let unbound_key = |role: &str| {
                let key = format!("unbound-work:{repo}#{issue}:{role}");
                known(&key).then_some(key)
            };
            // Ready task waiting for impl.
            let queued = t["queue"].is_object()
                && t["slot"].is_null()
                && !has_role("impl")
                && !rules.freezes.contains_key(repo);
            let repo_room = rules
                .fleet
                .open_prs
                .get(repo)
                .is_none_or(|&cap| open_by_repo.get(repo).copied().unwrap_or(0) < cap);
            if queued
                && n_has_room
                && repo_room
                && role_has_room("impl")
                && rules
                    .dispatch_hold
                    .holding_work(&task_ref, "impl")
                    .is_none()
                && let Some(key) = unbound_key("impl")
            {
                active_v3_keys.insert(key.clone());
                let since = t["state"]["since"]
                    .as_str()
                    .and_then(parse_stamp)
                    .or_else(|| t["queue"]["created_at"].as_str().and_then(parse_time))
                    .unwrap_or_else(|| track_since(first_seen, &key, now));
                if now - since >= limit {
                    let stamp = utc_stamp(since);
                    let body = json!({
                        "kind": "unbound_work",
                        "task": { "repo": repo, "issue": issue },
                        "role": "impl",
                        "since": stamp,
                        "limit": limit_secs("unbound_work", limit),
                    });
                    stalls.push(Stall::simple(
                        key,
                        Some(About {
                            repo: Some(repo.to_owned()),
                            issue: Some(issue),
                            ..About::default()
                        }),
                        body,
                        format!("ready task {repo}#{issue} has no impl worker since {stamp}"),
                    ));
                }
            }
            // Started task waiting for review with no reviewer worker bound.
            let needs_review = (t["state"]["name"].as_str() == Some("WAITING")
                && t["state"]["for"].as_str() == Some("review"))
                || t["waits"]["on"].as_str() == Some("review");
            if needs_review
                && !has_role("review")
                && role_has_room("review")
                && rules
                    .dispatch_hold
                    .holding_work(&task_ref, "review")
                    .is_none()
                && let Some(key) = unbound_key("review")
            {
                active_v3_keys.insert(key.clone());
                let since = t["state"]["since"]
                    .as_str()
                    .and_then(parse_stamp)
                    .or_else(|| t["waits"]["since"].as_str().and_then(parse_stamp))
                    .unwrap_or_else(|| track_since(first_seen, &key, now));
                if now - since >= limit {
                    let stamp = utc_stamp(since);
                    let body = json!({
                        "kind": "unbound_work",
                        "task": { "repo": repo, "issue": issue },
                        "role": "review",
                        "since": stamp,
                        "limit": limit_secs("unbound_work", limit),
                    });
                    stalls.push(Stall::simple(
                        key,
                        Some(About {
                            repo: Some(repo.to_owned()),
                            issue: Some(issue),
                            ..About::default()
                        }),
                        body,
                        format!("task {repo}#{issue} has no review worker since {stamp}"),
                    ));
                }
            }
        }
    }

    // 2. bound_after_task
    if let Some(limit) = limits.bound_after_task {
        for s in seats {
            let Some(parts) = s
                .get("parts")
                .filter(|p| p["kind"].as_str() == Some("worker"))
            else {
                continue;
            };
            let (Some(repo), Some(issue), Some(wkey)) = (
                parts["repo"].as_str(),
                parts["issue"].as_u64(),
                parts_key(parts),
            ) else {
                continue;
            };
            let task = task_by_key.get(&(repo.to_owned(), issue)).copied();
            let task_over = task.is_some_and(|t| {
                t["closed_at"].is_string()
                    || t["landed"].is_object()
                    || t["state"]["name"].as_str() == Some("DONE")
            });
            let pending = s["pending"].as_array().filter(|p| !p.is_empty()).cloned();
            let state = s["state"].as_str().unwrap_or("");
            let is_cleared_pending = state == "cleared" && pending.is_some();
            let is_still_bound = !matches!(state, "cleared" | "released") && task_over;
            if !is_cleared_pending && !is_still_bound {
                continue;
            }
            let key = format!("bound-after-task:{wkey}");
            active_v3_keys.insert(key.clone());
            let done_at = task.and_then(|t| {
                (t["state"]["name"].as_str() == Some("DONE"))
                    .then(|| t["state"]["since"].as_str().and_then(parse_stamp))
                    .flatten()
                    .or_else(|| t["closed_at"].as_str().and_then(parse_time))
            });
            let since = done_at.unwrap_or_else(|| track_since(first_seen, &key, now));
            if now - since >= limit {
                let stamp = utc_stamp(since);
                let mut body = json!({
                    "kind": "bound_after_task",
                    "worker": parts,
                    "since": stamp,
                    "limit": limit_secs("bound_after_task", limit),
                });
                if let Some(done) = done_at {
                    body["done_at"] = json!(utc_stamp(done));
                }
                if let Some(p) = pending {
                    body["pending"] = Value::Array(p);
                }
                stalls.push(Stall::simple(
                    key,
                    Some(About {
                        repo: Some(repo.to_owned()),
                        issue: Some(issue),
                        ..About::default()
                    }),
                    body,
                    format!("worker {wkey} still bound/clearing since {stamp}"),
                ));
            }
        }
    }

    // 3. handover_open
    if let Some(limit) = limits.handover {
        for t in tasks {
            if t["closed_at"].is_string() || t["landed"].is_object() {
                continue;
            }
            let (Some(repo), Some(issue)) = (t["repo"].as_str(), t["issue"].as_u64()) else {
                continue;
            };
            let Some(workers) = t["workers"].as_array() else {
                continue;
            };
            for w in workers {
                let Some(parts) = w
                    .get("worker")
                    .filter(|p| p["kind"].as_str() == Some("worker"))
                else {
                    continue;
                };
                let (Some(to), Some(host), Some(wkey)) = (
                    w["number"].as_u64().filter(|&n| n >= 1),
                    w["host"].as_str(),
                    parts_key(parts),
                ) else {
                    continue;
                };
                let seat = seat_by_parts.get(&wkey).copied();
                let seat_num = seat.and_then(|s| s["binding"]["number"].as_u64());
                let open = match seat_num {
                    Some(n) => n < to,
                    None => seat.is_none() || to > 1,
                };
                if !open {
                    continue;
                }
                let key = format!("handover-open:{wkey}:{to}");
                if seat.is_none() && !known(&key) {
                    continue;
                }
                active_v3_keys.insert(key.clone());
                let since = t["state"]["since"]
                    .as_str()
                    .and_then(parse_stamp)
                    .unwrap_or_else(|| track_since(first_seen, &key, now));
                if now - since >= limit {
                    let stamp = utc_stamp(since);
                    let mut body = json!({
                        "kind": "handover_open",
                        "worker": parts,
                        "to": to,
                        "host": host,
                        "since": stamp,
                        "limit": limit_secs("handover", limit),
                    });
                    if let Some(from) = seat_num.filter(|&n| n >= 1) {
                        body["from"] = json!(from);
                    }
                    stalls.push(Stall::simple(
                        key,
                        Some(About {
                            repo: Some(repo.to_owned()),
                            issue: Some(issue),
                            ..About::default()
                        }),
                        body,
                        format!(
                            "worker {wkey} handover to binding #{to} on {host} open since {stamp}"
                        ),
                    ));
                }
            }
        }
    }

    // 4. round_end_owed
    if let Some(limit) = limits.round_end_owed {
        for t in tasks {
            let (Some(repo), Some(issue), Some(since_str)) = (
                t["repo"].as_str(),
                t["issue"].as_u64(),
                overdue_push(t, now, limit),
            ) else {
                continue;
            };
            // Locate the task's worker (impl first, else any worker of the task).
            let worker_entry = t["workers"].as_array().and_then(|ws| {
                ws.iter()
                    .find(|w| w["worker"]["role"].as_str() == Some("impl"))
                    .or_else(|| ws.first())
            });
            let (parts, binding, host) = if let Some(w) = worker_entry {
                let (Some(p), Some(b), Some(h)) = (
                    w.get("worker").filter(|p| p.is_object()),
                    w["number"].as_u64().filter(|&n| n >= 1),
                    w["host"].as_str(),
                ) else {
                    continue;
                };
                (p.clone(), b, h.to_owned())
            } else {
                let found = seats.iter().find(|s| {
                    s["parts"]["kind"].as_str() == Some("worker")
                        && s["parts"]["repo"].as_str() == Some(repo)
                        && s["parts"]["issue"].as_u64() == Some(issue)
                });
                let Some(s) = found else { continue };
                let (Some(p), Some(b), Some(h)) = (
                    s.get("parts").filter(|p| p.is_object()),
                    s["binding"]["number"].as_u64().filter(|&n| n >= 1),
                    s["binding"]["host"].as_str().or_else(|| s["host"].as_str()),
                ) else {
                    continue;
                };
                (p.clone(), b, h.to_owned())
            };
            let Some(wkey) = parts_key(&parts) else {
                continue;
            };
            let key = format!("round-end-owed:{wkey}:{binding}");
            if worker_entry.is_none() && !known(&key) {
                continue;
            }
            let body = json!({
                "kind": "round_end_owed",
                "worker": parts,
                "binding": binding,
                "host": host,
                "since": since_str,
                "limit": limit_secs("round_end_owed", limit),
            });
            stalls.push(Stall::simple(
                key,
                Some(About {
                    repo: Some(repo.to_owned()),
                    issue: Some(issue),
                    ..About::default()
                }),
                body,
                format!(
                    "worker {wkey} binding #{binding} on {host} owes round end since {since_str}"
                ),
            ));
        }
    }

    first_seen.retain(|k, _| {
        !(k.starts_with("unbound-work:")
            || k.starts_with("bound-after-task:")
            || k.starts_with("handover-open:"))
            || active_v3_keys.contains(k)
    });
    stalls
}

/// Dispatch idle tracking moved from v2 `crates/gh/src/coord/idle.rs` and
/// `crates/gh/src/coord/repo_idle.rs`.
pub mod idle {
    use super::*;

    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub struct IdleSnapshot {
        #[serde(default)]
        pub checked_at: String,
        #[serde(default)]
        pub seats: BTreeMap<String, IdleEntry>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct IdleEntry {
        pub since: String,
    }

    impl IdleEntry {
        pub fn age(&self, now: DateTime<Utc>) -> TimeDelta {
            parse_stamp(&self.since).map_or(TimeDelta::zero(), |since| now - since)
        }
    }

    impl IdleSnapshot {
        /// Update idle seat tracking at `now`. If `max_gap` is `Some(gap)` and the time
        /// since `checked_at` exceeds `gap`, idleness restarts.
        pub fn observe(
            &mut self,
            now: DateTime<Utc>,
            max_gap: Option<TimeDelta>,
            hosts: &[HostRecord],
            busy_seats: &BTreeSet<String>,
            excluded: &BTreeSet<String>,
        ) {
            if let Some(prev) = parse_stamp(&self.checked_at) {
                if prev > now {
                    return;
                }
                if max_gap.is_some_and(|gap| now - prev > gap) {
                    self.seats.clear();
                }
            } else {
                self.seats.clear();
            }
            let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
            for seat in hosts.iter().flat_map(|h| &h.seats) {
                *counts.entry(seat.seat.as_str()).or_insert(0) += 1;
            }
            let idle: BTreeSet<String> = hosts
                .iter()
                .filter(|h| {
                    h.power.awake()
                        && h.bridge
                            .as_ref()
                            .is_none_or(|b| !b.upgrading && b.draining_since.is_none())
                })
                .flat_map(|h| &h.seats)
                .filter(|seat| {
                    seat.role == "implementor"
                        && !excluded.contains(&seat.seat)
                        && seat.held.is_none()
                        && seat.turn.is_none()
                        && counts.get(seat.seat.as_str()).copied() == Some(1)
                        && !busy_seats.contains(&seat.seat)
                })
                .map(|seat| seat.seat.clone())
                .collect();
            self.seats.retain(|seat, _| idle.contains(seat));
            self.checked_at = utc_stamp(now);
            for seat in idle {
                self.seats.entry(seat).or_insert_with(|| IdleEntry {
                    since: self.checked_at.clone(),
                });
            }
        }
    }

    /// Observe standing v2 implementor seats beside unassigned ready tasks in `doc.state.task.*`
    /// and emit `dispatch_idle` stalls when past `idle_intake_controller` or `idle_intake_owner`.
    pub fn check_dispatch_idle(
        snapshot: &mut IdleSnapshot,
        hosts: &[HostRecord],
        tasks: &[Value],
        rules: &Rules,
        limits: &Limits,
        now: DateTime<Utc>,
    ) -> Vec<Stall> {
        let controller = rules.controller_name();
        let mut busy_seats = BTreeSet::new();
        let mut has_ready_unassigned = false;
        for t in tasks {
            if t["closed_at"].is_string() || t["landed"].is_object() {
                continue;
            }
            if let Some(trees) = t["trees"].as_array() {
                for tree in trees {
                    if tree["review"].as_bool() != Some(true)
                        && let Some(seat) = tree["seat"].as_str()
                    {
                        busy_seats.insert(seat.to_owned());
                    }
                }
            }
            if let Some(pending) = t["pending"].as_array() {
                for p in pending {
                    if let Some(seat) = p["seat"].as_str() {
                        busy_seats.insert(seat.to_owned());
                    }
                }
            }
            if t["queue"].is_object()
                && t["slot"].is_null()
                && t["pending"].as_array().is_none_or(Vec::is_empty)
            {
                let repo = t["repo"].as_str().unwrap_or("");
                if rules.repos.is_empty() || rules.repos.iter().any(|r| r == repo) {
                    has_ready_unassigned = true;
                }
            }
        }
        let mut excluded: BTreeSet<String> =
            rules.implementor_pool.exclude.iter().cloned().collect();
        for h in hosts {
            for s in &h.seats {
                if rules
                    .dispatch_hold
                    .holding(&h.host, &s.seat, controller)
                    .is_some()
                {
                    excluded.insert(s.seat.clone());
                }
            }
        }
        snapshot.observe(now, None, hosts, &busy_seats, &excluded);
        if !has_ready_unassigned {
            return Vec::new();
        }
        let mut stalls = Vec::new();
        for (seat, entry) in &snapshot.seats {
            if !is_seat(seat) {
                continue;
            }
            let age = entry.age(now);
            for (name, lim) in [
                ("idle_intake_controller", limits.idle_intake_controller),
                ("idle_intake_owner", limits.idle_intake_owner),
            ] {
                let Some(limit) = lim else { continue };
                if age >= limit {
                    let body = json!({
                        "kind": "dispatch_idle",
                        "seat": seat,
                        "since": entry.since,
                        "limit": limit_secs(name, limit),
                    });
                    let summary =
                        format!("seat {seat} dispatch-idle since {} ({name})", entry.since);
                    stalls.push(Stall::simple(
                        format!("dispatch-idle:{seat}:{name}"),
                        None,
                        body,
                        summary,
                    ));
                }
            }
        }
        stalls
    }

    /// Per-repo idle-intake incident cursor moved from v2 `crates/gh/src/coord/repo_idle.rs`.
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub struct RepoCursor {
        pub checked: Option<DateTime<Utc>>,
        pub active: Option<RepoIncident>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct RepoIncident {
        pub since: DateTime<Utc>,
        pub id: u64,
    }

    impl RepoCursor {
        pub fn observe(
            &mut self,
            now: DateTime<Utc>,
            active: bool,
            max_gap: TimeDelta,
            revision: u64,
        ) -> bool {
            if self.checked.is_some_and(|t| t >= now) {
                return false;
            }
            if !active || self.checked.is_some_and(|t| now - t > max_gap) {
                self.active = None;
            }
            if active {
                self.active.get_or_insert(RepoIncident {
                    since: now,
                    id: revision + 1,
                });
            }
            self.checked = Some(now);
            true
        }
    }
}

/// Operator silent-ask observation moved from v2 `crates/gh/src/coord/operator.rs`.
pub mod operator {
    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct LandAsk {
        pub seq: u64,
        pub repo: String,
        pub pr: u64,
        pub head: String,
        pub asked_at: String,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct OpenAsk {
        pub seq: u64,
        pub repo: String,
        pub pr: u64,
        pub head: String,
        pub asked_at: DateTime<Utc>,
        pub acknowledged: bool,
        pub alerted: bool,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Seen {
        Current,
        Moved,
        Unknown,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct OperatorInbox {
        pub stream: String,
        pub checked_at: DateTime<Utc>,
        pub ack_floor: u64,
        pub last_ack_at: Option<DateTime<Utc>>,
        pub open: Vec<OpenAsk>,
        #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
        pub resolved: BTreeSet<u64>,
    }

    impl OperatorInbox {
        pub fn observe(
            stream: String,
            asks: Vec<LandAsk>,
            checked_at: DateTime<Utc>,
            (ack_floor, last_ack_at): (u64, Option<DateTime<Utc>>),
            seen: impl Fn(&LandAsk) -> Seen,
            previous: Option<&Self>,
        ) -> Self {
            let previous = previous.filter(|p| p.stream == stream);
            let last_ack_at = last_ack_at.or_else(|| {
                previous
                    .filter(|p| p.ack_floor == ack_floor)
                    .and_then(|p| p.last_ack_at)
            });
            let prior = previous.into_iter().flat_map(|p| &p.open);
            let alerted: BTreeSet<_> = prior.filter(|a| a.alerted).map(|a| a.seq).collect();
            let known: BTreeSet<_> = asks.iter().map(|a| a.seq).collect();
            let mut resolved: BTreeSet<u64> = previous
                .into_iter()
                .flat_map(|p| &p.resolved)
                .copied()
                .filter(|seq| known.contains(seq))
                .collect();
            let open = asks
                .into_iter()
                .filter(|ask| match seen(ask) {
                    Seen::Current => {
                        resolved.remove(&ask.seq);
                        true
                    }
                    Seen::Moved => false,
                    Seen::Unknown => !resolved.contains(&ask.seq),
                })
                .filter_map(|ask| {
                    Some(OpenAsk {
                        asked_at: parse_stamp(&ask.asked_at)?,
                        seq: ask.seq,
                        acknowledged: ask.seq <= ack_floor,
                        alerted: alerted.contains(&ask.seq),
                        repo: ask.repo,
                        pr: ask.pr,
                        head: ask.head,
                    })
                })
                .collect();
            Self {
                stream,
                checked_at,
                ack_floor,
                last_ack_at,
                open,
                resolved,
            }
        }

        pub fn due(&self, silent_after: TimeDelta) -> impl Iterator<Item = &OpenAsk> {
            self.open.iter().filter(move |a| {
                !a.acknowledged && !a.alerted && self.checked_at - a.asked_at > silent_after
            })
        }

        pub fn resolve(&mut self, seq: u64) {
            self.resolved.insert(seq);
            self.open.retain(|a| a.seq != seq);
        }

        pub fn mark_alerted(&mut self, seq: u64) {
            if let Some(ask) = self.open.iter_mut().find(|a| a.seq == seq) {
                ask.alerted = true;
            }
        }
    }
}

/// Build-watch candidate filter moved from v2 `crates/gh/src/buildwatch.rs`.
pub mod buildwatch {
    use super::*;
    use crate::fleet_health::BuildStatus;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum NotRunCause {
        InvalidRequest,
        NoBuilder,
        NoTester,
        Ended,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct BuildCandidate {
        pub id: String,
        pub repo: String,
        pub status: BuildStatus,
        pub not_run_cause: Option<NotRunCause>,
        pub dirty: bool,
    }

    pub fn candidate(repos: &[String], id: &str, b: &BuildCandidate) -> bool {
        matches!(b.status, BuildStatus::Fail | BuildStatus::NotRun)
            && b.not_run_cause != Some(NotRunCause::InvalidRequest)
            && !b.dirty
            && b.id == id
            && is_repo(&b.repo)
            && repos.iter().any(|r| r == &b.repo)
    }
}
