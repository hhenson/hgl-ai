//! `hgl-ai schedule add|remove|list|trigger` (design/components/scheduler.md, hgl-ai#1018).

use std::collections::BTreeMap;

use anyhow::bail;
use hgl_ai_bus::Bus;
use hgl_ai_config::parse_duration;
use hgl_ai_proto::timer::{
    Cron, DEFAULT_GRACE, DEFAULT_NOT_AFTER, Schedule, ScheduleDef, ScheduleSource, ScheduleSpec,
    Secs, TimerName, TriggerRequest, secs_to_stamp,
};
use hgl_ai_proto::{parse_stamp, utc_now_stamp};
use serde::Serialize;

use super::{Ctx, EXIT_OK};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// List registered schedules with their last ran and next due instants.
    List,
    /// Add or update a dynamic schedule (owner or controller).
    Add {
        /// Schedule name (`[a-z0-9][a-z0-9_=-]{0,63}`).
        name: String,
        /// Fixed interval (e.g. `5m`, `1h`).
        #[arg(long, conflicts_with_all = ["cron", "at"])]
        every: Option<String>,
        /// Optional offset for `--every` (e.g. `30s`).
        #[arg(long, requires = "every")]
        offset: Option<String>,
        /// Five-field cron expression (e.g. `"0 * * * *"`).
        #[arg(long, conflicts_with_all = ["every", "at"])]
        cron: Option<String>,
        /// IANA time zone for `--cron` (default `UTC`).
        #[arg(long, requires = "cron")]
        tz: Option<String>,
        /// One-shot UTC stamp (`YYYYMMDDTHHMMSSZ`).
        #[arg(long, conflicts_with_all = ["every", "cron"])]
        at: Option<String>,
        /// Maximum catch-up lateness (default `5m`; `0s` disables late catch-up).
        #[arg(long)]
        grace: Option<String>,
        /// Tick freshness window (`not_after = fired_at + this`; default `5m`).
        #[arg(long)]
        not_after: Option<String>,
    },
    /// Remove a dynamic schedule (owner or controller).
    Remove {
        /// Schedule name to remove.
        name: String,
    },
    /// Queue a manual trigger for a schedule (last-writer-wins: replaces any unprocessed
    /// trigger for the same schedule before the scheduler's next step).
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

fn parse_secs(raw: &str, flag: &str) -> anyhow::Result<Secs> {
    let d = parse_duration(raw)
        .ok_or_else(|| anyhow::anyhow!("invalid duration for {flag}: {raw:?}"))?;
    Secs::try_from(d.as_secs())
        .map_err(|_| anyhow::anyhow!("duration for {flag} out of range: {raw:?}"))
}

fn actor_name(bus: &Bus) -> String {
    if let Ok(seat) = std::env::var("HGL_AI_SEAT")
        && !seat.trim().is_empty()
    {
        return seat.trim().chars().take(64).collect();
    }
    let who = bus.who();
    who.split_whitespace()
        .next()
        .unwrap_or("cli")
        .chars()
        .take(64)
        .collect()
}

fn trigger_id(now_stamp: &str) -> String {
    let nanos = chrono::Utc::now().timestamp_subsec_nanos();
    format!("trig-{now_stamp}-{}-{nanos:09}", std::process::id())
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    let bus = Bus::connect(&cfg).await?;
    match args.cmd {
        Cmd::List => {
            let mut rows: BTreeMap<TimerName, ListRow> = BTreeMap::new();
            for st in bus.schedule_list().await? {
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
            // Include dynamic definitions not yet reconciled by a stopped scheduler.
            for def in bus.schedule_defs().await? {
                rows.entry(def.name.clone()).or_insert_with(|| ListRow {
                    name: def.name.to_string(),
                    schedule: def.spec.schedule.to_string(),
                    source: ScheduleSource::Dynamic,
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
            if ctx.json {
                println!("{}", serde_json::to_string_pretty(&list)?);
            } else if list.is_empty() {
                println!("no schedules registered");
            } else {
                println!(
                    "{:<20} {:<22} {:<8} {:<18} {:<18} misses",
                    "schedule", "spec", "source", "last ran", "next"
                );
                for r in list {
                    let last = r.last_ran.as_deref().unwrap_or("-");
                    let next =
                        r.next
                            .as_deref()
                            .unwrap_or(if r.pending { "(pending)" } else { "-" });
                    println!(
                        "{:<20} {:<22} {:<8} {:<18} {:<18} {}",
                        r.name, r.schedule, r.source, last, next, r.misses
                    );
                }
            }
        }
        Cmd::Add {
            name,
            every,
            offset,
            cron,
            tz,
            at,
            grace,
            not_after,
        } => {
            let name = TimerName::new(&name)?;
            let schedule = if let Some(every) = every {
                let period = parse_secs(&every, "--every")?;
                let offset = match offset {
                    Some(o) => parse_secs(&o, "--offset")?,
                    None => 0,
                };
                Schedule::Every { period, offset }
            } else if let Some(expr) = cron {
                let tz = tz.as_deref().unwrap_or("UTC");
                Schedule::Cron(Cron::new(&expr, tz)?)
            } else if let Some(at) = at {
                let dt = parse_stamp(&at)
                    .ok_or_else(|| anyhow::anyhow!("--at {at:?}: expected YYYYMMDDTHHMMSSZ"))?;
                Schedule::At { at: dt.timestamp() }
            } else {
                bail!("specify one of --every, --cron or --at");
            };
            let grace = match grace {
                Some(g) => parse_secs(&g, "--grace")?,
                None => DEFAULT_GRACE,
            };
            let not_after = match not_after {
                Some(n) => parse_secs(&n, "--not-after")?,
                None => DEFAULT_NOT_AFTER,
            };
            let spec = ScheduleSpec {
                schedule,
                not_after,
                grace,
            };
            spec.check().map_err(|e| anyhow::anyhow!("{e}"))?;
            if let Some(st) = bus.schedule_get(&name).await?
                && st.source == ScheduleSource::Config
            {
                bail!(
                    "schedule `{name}` is configured in config.toml; edit config.toml to change it"
                );
            }
            let def = ScheduleDef {
                name: name.clone(),
                spec,
                by: actor_name(&bus),
                at: utc_now_stamp(),
            };
            let rev = bus.schedule_def_put(&def).await?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "schedule": name.as_str(),
                        "spec": def.spec.schedule.to_string(),
                        "revision": rev,
                    })
                );
            } else {
                println!("added schedule {name} ({})", def.spec.schedule);
            }
        }
        Cmd::Remove { name } => {
            let name = TimerName::new(&name)?;
            if bus.schedule_def_get(&name).await?.is_none() {
                if let Some(st) = bus.schedule_get(&name).await?
                    && st.source == ScheduleSource::Config
                {
                    bail!(
                        "schedule `{name}` is configured in config.toml; edit config.toml to remove it"
                    );
                }
                bail!("schedule `{name}` not found");
            }
            bus.schedule_def_del(&name).await?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::json!({ "schedule": name.as_str(), "removed": true })
                );
            } else {
                println!("removed schedule {name}");
            }
        }
        Cmd::Trigger { name } => {
            let name = TimerName::new(&name)?;
            let exists = bus.schedule_get(&name).await?.is_some()
                || bus.schedule_def_get(&name).await?.is_some();
            if !exists {
                bail!("schedule `{name}` not found");
            }
            let at = utc_now_stamp();
            let id = trigger_id(&at);
            let req = TriggerRequest {
                id: id.clone(),
                by: actor_name(&bus),
                at,
            };
            let rev = bus.schedule_trigger_put(&name, &req).await?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "schedule": name.as_str(),
                        "trigger_id": id,
                        "revision": rev,
                        "coalescing": "last-writer-wins",
                    })
                );
            } else {
                println!("queued manual trigger for schedule {name} ({id})");
            }
        }
    }
    Ok(EXIT_OK)
}
