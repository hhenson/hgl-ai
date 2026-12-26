//! `hgl-ai schedule list|trigger` (moved from v2 `crates/hgl-ai/src/cmd/schedule.rs`
//! at `96f595fd`). `add` and `remove` belong to `units/rules/`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use chrono::Duration;
use clap::{Parser, Subcommand};
use hgl_ai_kit::clock::utc_stamp;
use hgl_ai_kit::command::{Done, Usage, WithValue};
use hgl_ai_kit::{Answer, Draft, Hub, Reply, State};
use serde::Serialize;
use serde_json::{Value, json};

use crate::schedule::Secs;
use crate::store::{read_rules_schedules, schedule_list};
use crate::wire::{ScheduleSource, TRIGGER_KIND, TRIGGER_MAX_AGE, TimerName, secs_to_stamp};

const USAGE_TEXT: &str = "scheduler: hgl-ai schedule <list|trigger NAME>";

static TRIGGER_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Parser)]
#[command(name = "schedule", no_binary_name = true)]
struct ScheduleCli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List registered schedules with their last ran and next due instants.
    List,
    /// Request a manual trigger for a schedule via `req.scheduler.trigger.v1`.
    Trigger {
        /// Schedule name to trigger.
        name: String,
    },
}

#[derive(Debug, Serialize)]
struct ListRow {
    name: String,
    schedule: String,
    source: ScheduleSource,
    last_ran: Option<String>,
    last_due: Option<String>,
    last_manual: Option<String>,
    next: Option<String>,
    seq: u64,
    misses: u64,
    grace_secs: Secs,
    not_after_secs: Secs,
    pending: bool,
}

/// Whether `args` start the scheduler service (`serve`, `run`, or bare executable).
pub fn serves(args: &[String]) -> Result<bool> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        [] | ["serve"] | ["run"] | ["scheduler", "serve"] | ["scheduler", "run"] => Ok(true),
        ["schedule"] | ["scheduler"] => Err(Usage(USAGE_TEXT.into()).into()),
        _ => Ok(false),
    }
}

/// Resolve the human/seat actor name recorded in `req.scheduler.trigger.v1`'s `by` field.
pub fn actor_name(hub: &dyn Hub, env: &BTreeMap<OsString, OsString>) -> String {
    if let Some(seat) = env.get(OsStr::new("HGL_AI_SEAT")).and_then(|v| v.to_str()) {
        let trimmed = seat.trim();
        if !trimmed.is_empty() {
            return trimmed.chars().take(64).collect();
        }
    }
    let who = hub.identity();
    who.split_whitespace()
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("cli")
        .chars()
        .take(64)
        .collect()
}

/// Generate a unique trigger request id (`trig-<stamp>-<pid>-<seq>`).
pub fn trigger_id(now_stamp: &str) -> String {
    let seq = TRIGGER_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("trig-{now_stamp}-{}-{seq:09}", std::process::id())
}

/// Execute `hgl-ai schedule list|trigger` against `hub`.
pub async fn run(
    hub: &dyn Hub,
    args: &[String],
    request: Option<&Value>,
    env: &BTreeMap<OsString, OsString>,
) -> Result<Done> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let words = words.strip_prefix(&["schedule"]).unwrap_or(&words);
    if let Some(body) = request {
        if words != ["trigger"] {
            return Err(Usage("--request requires `schedule trigger`".into()).into());
        }
        return send_trigger_body(hub, body.clone()).await;
    }
    let parsed = ScheduleCli::try_parse_from(words).map_err(|e| Usage(e.to_string()))?;
    match parsed.cmd {
        Cmd::List => list(hub).await,
        Cmd::Trigger { name } => trigger(hub, &name, env).await,
    }
}

async fn list(hub: &dyn Hub) -> Result<Done> {
    let mut rows: BTreeMap<TimerName, ListRow> = BTreeMap::new();
    for st in schedule_list(hub).await? {
        rows.insert(
            st.name.clone(),
            ListRow {
                name: st.name.to_string(),
                schedule: st.schedule_text,
                source: st.source,
                last_ran: st.last_ran.map(secs_to_stamp),
                last_due: st.last_due.map(secs_to_stamp),
                last_manual: st.last_manual.map(secs_to_stamp),
                next: st.next.map(secs_to_stamp),
                seq: st.seq,
                misses: st.misses,
                grace_secs: st.spec.grace,
                not_after_secs: st.spec.not_after,
                pending: false,
            },
        );
    }
    // Include schedule rows from `doc.rules.rules` not yet reconciled by a stopped scheduler.
    for def in read_rules_schedules(hub).await?.valid {
        rows.entry(def.name.clone()).or_insert_with(|| ListRow {
            name: def.name.to_string(),
            schedule: def.spec.schedule.to_string(),
            source: ScheduleSource::Rules,
            last_ran: None,
            last_due: None,
            last_manual: None,
            next: None,
            seq: 0,
            misses: 0,
            grace_secs: def.spec.grace,
            not_after_secs: def.spec.not_after,
            pending: true,
        });
    }
    let list: Vec<ListRow> = rows.into_values().collect();
    let value = serde_json::to_value(&list)?;
    let text = if list.is_empty() {
        "no schedules registered".to_string()
    } else {
        let mut out = String::new();
        writeln!(
            out,
            "{:<20} {:<22} {:<8} {:<18} {:<18} misses",
            "schedule", "spec", "source", "last ran", "next"
        )
        .unwrap();
        for r in &list {
            let last = r.last_ran.as_deref().unwrap_or("-");
            let next = r
                .next
                .as_deref()
                .unwrap_or(if r.pending { "(pending)" } else { "-" });
            writeln!(
                out,
                "{:<20} {:<22} {:<8} {:<18} {:<18} {}",
                r.name, r.schedule, r.source, last, next, r.misses
            )
            .unwrap();
        }
        out.trim_end().to_string()
    };
    Ok(Done::new(value, text))
}

async fn trigger(
    hub: &dyn Hub,
    raw_name: &str,
    env: &BTreeMap<OsString, OsString>,
) -> Result<Done> {
    let name = TimerName::new(raw_name)?;
    let by = actor_name(hub, env);
    let body = json!({
        "schedule": name.as_str(),
        "by": by,
    });
    send_trigger_body(hub, body).await
}

async fn send_trigger_body(hub: &dyn Hub, body: Value) -> Result<Done> {
    let schedule = body
        .get("schedule")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let now = hub.clock().now();
    let deadline = now + Duration::seconds(TRIGGER_MAX_AGE);
    let draft = Draft::new(TRIGGER_KIND, body).id(trigger_id(&utc_stamp(now)));
    match hub.request(draft, deadline).await? {
        Answer::NoAnswer { id } => bail!("no answer for {id}, outcome unknown"),
        Answer::Reply(msg) => {
            let (id, reply) = Reply::of(&msg.body).context("invalid scheduler reply")?;
            if reply
                .value
                .as_ref()
                .is_some_and(|value| value["outcome"] == "unknown")
            {
                return Err(WithValue::new(anyhow!("outcome unknown for {id}"), msg.body).into());
            }
            if reply.state == State::Refused {
                let reason = reply.reason.unwrap_or_else(|| "refused".into());
                return Err(WithValue::new(anyhow!("refused: {reason}"), msg.body).into());
            }
            let value = json!({
                "schedule": schedule,
                "trigger_id": id,
                "state": reply.state,
                "coalescing": "one-tick-per-request-second",
            });
            let text = format!("queued manual trigger for schedule {schedule} ({id})");
            Ok(Done::new(value, text))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use hgl_ai_kit::hub::memory::MemoryHub;

    use super::*;
    use crate::service;
    use crate::wire::RULES_DOC;

    #[test]
    fn actor_name_prefers_env_seat_and_truncates_to_64() {
        let (memory, _) = MemoryHub::scripted();
        let hub = memory.connect("operator");
        let empty = BTreeMap::new();
        assert_eq!(actor_name(&hub, &empty), "operator");

        let mut env = BTreeMap::new();
        env.insert(OsString::from("HGL_AI_SEAT"), OsString::from("controller"));
        assert_eq!(actor_name(&hub, &env), "controller");

        env.insert(
            OsString::from("HGL_AI_SEAT"),
            OsString::from("s".repeat(100)),
        );
        assert_eq!(actor_name(&hub, &env).len(), 64);
    }

    #[test]
    fn serves_parses_service_and_group_forms() {
        assert!(serves(&[]).unwrap());
        assert!(serves(&["serve".into()]).unwrap());
        assert!(serves(&["run".into()]).unwrap());
        assert!(serves(&["scheduler".into(), "run".into()]).unwrap());
        assert!(!serves(&["schedule".into(), "list".into()]).unwrap());
        assert!(!serves(&["list".into()]).unwrap());
        assert!(serves(&["schedule".into()]).is_err());
    }

    #[tokio::test]
    async fn schedule_cli_list_and_trigger() {
        let (memory, _) = MemoryHub::scripted();
        memory.only(TRIGGER_KIND, &["operator"]);
        let rules = memory.connect("rules");
        rules
            .doc_create(
                RULES_DOC,
                json!({
                    "schedules": {
                        "watch": {
                            "name": "watch",
                            "spec": {
                                "schedule": { "every": { "period": 300, "offset": 0 } },
                                "not_after": 300,
                                "grace": 300
                            },
                            "by": "owner",
                            "at": "20261218T000000Z"
                        }
                    }
                }),
            )
            .await
            .unwrap();

        let sched_hub: Arc<dyn Hub> = Arc::new(memory.connect("scheduler"));
        let op = memory.connect("operator");
        let env = BTreeMap::new();

        // Before the scheduler starts, `schedule list` shows the pending rule.
        let before = run(&op, &["schedule".into(), "list".into()], None, &env)
            .await
            .unwrap();
        assert_eq!(before.value.as_array().unwrap().len(), 1);
        assert_eq!(before.value[0]["name"], "watch");
        assert_eq!(before.value[0]["pending"], true);
        assert!(before.text.contains("(pending)"));

        // Start the scheduler: `schedule list` shows reconciled state and `trigger` fires a tick.
        let (running, driver) = service::start_with(sched_hub, "host-1:1".into())
            .await
            .unwrap();
        let listed = run(&op, &["schedule".into(), "list".into()], None, &env)
            .await
            .unwrap();
        assert_eq!(listed.value[0]["name"], "watch");
        assert_eq!(listed.value[0]["pending"], false);
        assert_eq!(listed.value[0]["next"], "20261218T000500Z");

        let triggered = run(
            &op,
            &["schedule".into(), "trigger".into(), "watch".into()],
            None,
            &env,
        )
        .await
        .unwrap();
        assert_eq!(triggered.value["schedule"], "watch");
        assert_eq!(triggered.value["state"], "accepted");
        assert!(triggered.text.contains("queued manual trigger"));

        // Unknown schedule is refused.
        let err = run(
            &op,
            &["schedule".into(), "trigger".into(), "missing".into()],
            None,
            &env,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("no such schedule"), "{err}");

        running.stop().await.unwrap();
        driver.stop().await.unwrap();
    }
}
