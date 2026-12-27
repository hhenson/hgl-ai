//! `hgl-ai schedule list|trigger|tick` (moved from v2 `crates/hgl-ai/src/cmd/schedule.rs`
//! at `96f595fd`). `add` and `remove` belong to `units/rules/`.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::sync::Arc;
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
use crate::wire::{
    Attribution, ScheduleSource, TRIGGER_KIND, TRIGGER_MAX_AGE, TimerName, secs_to_stamp,
};

const USAGE_TEXT: &str = "scheduler: hgl-ai schedule <list|trigger NAME|tick NAME --reason TEXT>";

static TRIGGER_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Parser)]
#[command(name = "schedule", no_binary_name = true)]
struct ScheduleCli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
pub enum Cmd {
    /// List registered schedules with their last ran and next due instants.
    List,
    /// Request a manual trigger for a schedule via `req.scheduler.trigger.v1`.
    Trigger {
        /// Schedule name to trigger.
        name: String,
    },
    #[command(skip)]
    TriggerBody(Value),
    /// Give one scheduled tick under the generator lease (operator only).
    Tick {
        name: TimerName,
        #[arg(long, value_parser = reason_line)]
        reason: String,
    },
}

fn reason_line(text: &str) -> Result<String, String> {
    if text.trim().is_empty() || text.len() > 200 || text.contains(char::is_control) {
        return Err("reason must be one line of 1 to 200 bytes".into());
    }
    Ok(text.trim().to_owned())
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

/// Parse before reading any credentials.
pub fn parse(args: &[String], request: Option<&Value>) -> Result<Cmd> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let words = words.strip_prefix(&["schedule"]).unwrap_or(&words);
    if let Some(body) = request {
        if words != ["trigger"] {
            return Err(Usage("--request requires `schedule trigger`".into()).into());
        }
        return Ok(Cmd::TriggerBody(body.clone()));
    }
    let parsed = ScheduleCli::try_parse_from(words).map_err(|e| Usage(e.to_string()))?;
    Ok(parsed.cmd)
}

impl Cmd {
    /// Open the scheduler connection only after authenticating the caller.
    pub async fn run(
        self,
        hub: &dyn Hub,
        env: &BTreeMap<OsString, OsString>,
        scheduler: impl Future<Output = Result<Arc<dyn Hub>>>,
    ) -> Result<Done> {
        match self {
            Cmd::List => list(hub).await,
            Cmd::Trigger { name } => trigger(hub, &name, env).await,
            Cmd::TriggerBody(body) => send_trigger_body(hub, body).await,
            Cmd::Tick { name, reason } => {
                let by = hub.identity();
                if by != "operator" {
                    bail!("schedule tick requires the operator identity");
                }
                let scheduler = scheduler.await?;
                if scheduler.identity() != "scheduler" {
                    bail!("schedule tick requires the scheduler key in [scheduler.hub]");
                }
                let audit = Attribution {
                    by: by.into(),
                    reason,
                };
                let tick = crate::runner::tick_once(scheduler, &name, audit).await?;
                let Some(tick) = tick else {
                    return Ok(Done::new(
                        json!({"schedule": name, "published": false}),
                        format!("no tick due for {name}"),
                    ));
                };
                let due = secs_to_stamp(tick.due);
                Ok(Done::new(
                    json!({"schedule": name, "published": true, "id": tick.id, "due": due}),
                    format!("published {name} tick for {due} ({})", tick.id),
                ))
            }
        }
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
    use hgl_ai_kit::hub::memory::MemoryHub;

    use super::*;
    use crate::service;
    use crate::wire::{HB_DOC, LEASE_DOC, RULES_DOC, TICK_KIND};
    use crate::{StoreError, schedule_get};

    async fn run(
        hub: &dyn Hub,
        args: &[String],
        request: Option<&Value>,
        env: &BTreeMap<OsString, OsString>,
    ) -> Result<Done> {
        parse(args, request)?
            .run(hub, env, async {
                panic!("unexpected scheduler connection")
            })
            .await
    }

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

    fn tick_args(name: &str, reason: &str) -> [String; 5] {
        ["schedule", "tick", name, "--reason", reason].map(String::from)
    }

    async fn tick(memory: &MemoryHub, name: &str, reason: &str) -> Result<Done> {
        let op = memory.connect("operator");
        let env = BTreeMap::from([("HGL_AI_SEAT".into(), "someone-else".into())]);
        parse(&tick_args(name, reason), None)?
            .run(&op, &env, async {
                Ok(Arc::new(memory.connect("scheduler")) as Arc<dyn Hub>)
            })
            .await
    }

    async fn register(memory: &MemoryHub) {
        let row = |name| {
            json!({
                "name": name, "by": "owner", "at": "20261218T000000Z",
                "spec": {"schedule": {"every": {"period": 300, "offset": 0}},
                         "not_after": 120, "grace": 60}
            })
        };
        memory
            .connect("rules")
            .doc_create(
                RULES_DOC,
                json!({"schedules": {"roll": row("roll"), "watch": row("watch")}}),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn tick_checks_reason_and_both_identities_before_taking_the_lease() {
        let (memory, _) = MemoryHub::scripted();
        let args = tick_args("roll", "service down");
        assert!(parse(&args[..3], None).is_err());
        assert!(parse(&args, Some(&json!({}))).is_err());
        for bad in [" ", "two\nlines", &"x".repeat(201)] {
            assert!(parse(&tick_args("roll", bad), None).is_err());
        }
        let env = BTreeMap::from([("HGL_AI_SEAT".into(), "operator".into())]);
        for caller in ["relay", "bridge", "console", "scheduler"] {
            let err = run(&memory.connect(caller), &args, None, &env)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("operator identity"));
        }
        let op = memory.connect("operator");
        let err = parse(&args, None)
            .unwrap()
            .run(&op, &env, async {
                Ok(Arc::new(memory.connect("operator")) as Arc<dyn Hub>)
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("scheduler key"));
        assert!(memory.writes().is_empty());
    }

    #[tokio::test]
    async fn offline_tick_is_one_named_slot_across_retries_and_service_restart() {
        let (memory, clock) = MemoryHub::scripted();
        register(&memory).await;
        let hub = Arc::new(memory.connect("scheduler"));
        assert!(tick(&memory, "unknown", "down").await.is_err());
        let first = tick(&memory, "roll", "service down").await.unwrap();
        assert_eq!(first.value["published"], true);
        clock.advance(Duration::seconds(15));
        let again = tick(&memory, "roll", "retry").await.unwrap();
        assert_eq!(again.value["published"], false);
        assert_eq!(memory.sent_calls().len(), 1);
        let msg = memory.stored()[0].decode().unwrap();
        assert_eq!(msg.env.kind, TICK_KIND);
        assert_eq!(msg.env.sender, "scheduler");
        assert_eq!(
            msg.body,
            json!({
                "schedule": "roll", "seq": 1, "by": "operator", "reason": "service down",
                "due": "20261218T000000Z", "not_after": "20261218T000200Z"
            })
        );
        assert!(hub.doc_get(HB_DOC).await.unwrap().is_none());
        assert_eq!(schedule_list(hub.as_ref()).await.unwrap().len(), 1);
        let (running, driver) = service::start_with(hub, "service".into()).await.unwrap();
        let ticks = || {
            memory
                .stored()
                .into_iter()
                .filter(|s| s.subject == TICK_KIND)
        };
        assert_eq!(ticks().count(), 1);
        let err = tick(&memory, "roll", "busy").await.unwrap_err();
        assert!(err.downcast_ref::<StoreError>().unwrap().is_held());
        running.stop().await.unwrap();
        driver.stop().await.unwrap();
        clock.advance(Duration::seconds(300));
        let next = tick(&memory, "roll", "down again").await.unwrap();
        assert_eq!(next.value["due"], "20261218T000500Z");
        assert_eq!(ticks().nth(1).unwrap().decode().unwrap().body["seq"], 2);
    }

    #[tokio::test]
    async fn tick_respects_grace_and_a_slot_already_given_by_the_service() {
        let (memory, clock) = MemoryHub::scripted();
        register(&memory).await;
        clock.advance(Duration::seconds(61));
        assert_eq!(
            tick(&memory, "roll", "late").await.unwrap().value["published"],
            false
        );

        let hub = Arc::new(memory.connect("scheduler"));
        let (running, driver) = service::start_with(hub.clone(), "service".into())
            .await
            .unwrap();
        running.stop().await.unwrap();
        driver.stop().await.unwrap();
        clock.advance(Duration::seconds(239));
        let (running, driver) = service::start_with(hub, "service".into()).await.unwrap();
        running.stop().await.unwrap();
        driver.stop().await.unwrap();
        let before = memory.sent_calls();
        assert!(before.iter().any(|(kind, _)| kind == TICK_KIND));
        assert_eq!(
            tick(&memory, "roll", "retry").await.unwrap().value["published"],
            false
        );
        assert_eq!(memory.sent_calls(), before);
    }

    #[tokio::test]
    async fn interrupted_tick_reuses_the_original_id_and_reason() {
        for (point, after) in [(TICK_KIND, 0), (LEASE_DOC, 2)] {
            let (memory, _) = MemoryHub::scripted();
            register(&memory).await;
            memory.cut(point, after);
            assert!(tick(&memory, "roll", "original").await.is_err());
            let hub = memory.connect("scheduler");
            let name = TimerName::new("roll").unwrap();
            let state = schedule_get(&hub, &name).await.unwrap().unwrap();
            let pending = state.pending_tick.unwrap();
            tick(&memory, "roll", "retry").await.unwrap();
            assert_eq!(memory.stored().len(), 1);
            let msg = memory.stored()[0].decode().unwrap();
            assert_eq!(msg.env.id, pending.id);
            assert_eq!(msg.body["reason"], "original");
            assert!(
                schedule_get(&hub, &name)
                    .await
                    .unwrap()
                    .unwrap()
                    .pending_tick
                    .is_none()
            );
        }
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
