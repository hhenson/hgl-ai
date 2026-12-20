//! Command front end. A run returns its accepted id. Results arrive on
//! the hub, including the note that starts the next turn.
use crate::{
    build::{Summary, check_build_id, new_build_id},
    lane::{Lane, Settings},
    service::{Builder, Worker, records},
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply, State, UtcClock,
    command::{Command, Ctx, Done},
    hub::nats::NatsHub,
    settings::{self, HubSettings},
    testing::player::Contracts,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
pub struct Build;
impl Command for Build {
    fn unit(&self) -> &str {
        "builder"
    }
    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }
    fn run(&self, ctx: &Ctx) -> Result<Done> {
        let mut args = ctx.args.as_slice();
        if matches!(args.first().map(String::as_str), Some("builder" | "build")) {
            args = &args[1..];
        }
        let (cmd, args) = args
            .split_first()
            .context("expected build or builder command")?;
        if cmd == "recipe" && args.len() == 1 {
            let r = crate::Recipe::parse(&std::fs::read_to_string(&args[0])?)?;
            return display(serde_json::to_value(r)?);
        }
        let path = ctx.host_file()?;
        let config: HubSettings = settings::load_from(&path, "hub")?;
        tokio::runtime::Runtime::new()?.block_on(async {
            let hub = Arc::new(
                NatsHub::connect(&config.url, &config.credential_path()?, Arc::new(UtcClock))
                    .await?,
            );
            match cmd.as_str() {
                "serve" | "drain" | "retire" | "resume" | "handover" | "shell" | "recipe" => {
                    let cfg: Settings = settings::load_from(&path, "builder")?;
                    administer(hub, cfg, cmd, args).await
                }
                _ => client(hub.as_ref(), cmd, args, ctx.request.clone()).await,
            }
        })
    }
}
fn display(value: Value) -> Result<Done> {
    let text = serde_json::to_string_pretty(&value)?;
    Ok(Done::new(value, text))
}
async fn administer(h: Arc<dyn Hub>, cfg: Settings, cmd: &str, args: &[String]) -> Result<Done> {
    if cmd == "shell" {
        let id = args.first().context("shell BUILD")?;
        check_build_id(id)?;
        let d = h
            .doc_get(&format!("doc.builder.build.{id}"))
            .await?
            .context("unknown build")?;
        ensure!(d.value["host"] == cfg.host, "run shell on the build host");
        let lane = Lane::new(cfg).await?;
        ensure!(
            !matches!(d.value["status"].as_str(), Some("running" | "queued")),
            "build in progress"
        );
        let result = (|| -> Result<_> {
            let (ws, _) = lane.take(&d.value)?;
            Ok(lane.exec.shell(&ws, &crate::driver::build_env(id, &ws))?)
        })();
        lane.free_owned(id)?;
        let status = result?;
        ensure!(status == 0, "shell exited {status}");
        return display(Value::Null);
    }
    if cmd == "recipe" {
        ensure!(
            args.len() == 2 && args[0] == "activate",
            "recipe activate UNIT"
        );
        Lane::new(cfg).await?.refresh_recipe(&args[1])?;
        return display(json!({"unit":args[1]}));
    }
    ensure!(args.is_empty(), "unexpected arguments");
    let key = format!("doc.builder.control.{}", cfg.host);
    if cmd != "serve" {
        let mode = match cmd {
            "resume" => "active",
            "drain" => "draining",
            "retire" => "retired",
            "handover" => "handover",
            _ => bail!("unknown command"),
        };
        let value = json!({"state":mode});
        match h.doc_get(&key).await? {
            Some(d) => h.doc_update(&key, value.clone(), d.revision).await?,
            None => h.doc_create(&key, value.clone()).await?,
        };
        return display(value);
    }
    let contracts =
        Contracts::open(std::slice::from_ref(&cfg.contracts)).map_err(anyhow::Error::msg)?;
    let lane = Lane::new(cfg).await?;
    let _lock = crate::lock::FileLock::try_lock(&lane.cfg.root.join("builder.lock"))?
        .context("already serving")?;
    // Only the successor holding the service lock consumes a handover.
    if let Some(d) = h.doc_get(&key).await?
        && d.value["state"] == "handover"
    {
        h.doc_update(&key, json!({"state":"active"}), d.revision)
            .await?;
    }
    let worker = Worker::new(lane);
    let mut ownership = worker.start(h.clone()).await?;
    let running = Builder::service(h.clone())
        .start(Builder::new(contracts, worker.clone()))
        .await?;
    let mut control = h.doc_watch(&key).await?;
    use futures::StreamExt;
    loop {
        tokio::select! {
            result=&mut ownership=>{result??;break}
            signal=tokio::signal::ctrl_c()=>{signal?;break}
            update=control.next()=>{
                let d=update.context("control stream ended")??;
                if d.value["state"]=="handover"||d.value["state"]=="retired"{break}
            }
        }
    }
    running.stop().await?;
    worker.quiesce();
    worker.drained().await;
    ownership.abort();
    display(json!({"stopped":true}))
}
async fn client(h: &dyn Hub, cmd: &str, args: &[String], request: Option<Value>) -> Result<Done> {
    match cmd {
        "list" | "speed" => {
            let mut rows = records(h).await?;
            if let Some(unit) = args.first() {
                rows.retain(|r| r["unit"] == unit.as_str());
            }
            if cmd == "list" {
                return display(rows.into());
            }
            let mut groups: BTreeMap<String, Vec<Summary>> = BTreeMap::new();
            for r in rows.iter().filter(|r| {
                r["status"] == "pass" && r["reused"].is_null() && r["replaced"].is_null()
            }) {
                let key = format!(
                    "{}/{}/{}-{}",
                    r["repo"], r["unit"], r["platform"], r["arch"]
                );
                groups
                    .entry(key.replace('"', ""))
                    .or_default()
                    .push(serde_json::from_value(r.clone())?);
            }
            let report: BTreeMap<_, _> = groups
                .iter()
                .map(|(k, rows)| (k, summarize(&rows.iter().collect::<Vec<_>>())))
                .collect();
            display(serde_json::to_value(report)?)
        }
        "status" => {
            let id = args.first().context("status BUILD")?;
            check_build_id(id)?;
            display(
                h.doc_get(&format!("doc.builder.build.{id}"))
                    .await?
                    .context("unknown build")?
                    .value,
            )
        }
        "run" | "again" | "log" | "artifact" => {
            let mut b = request.unwrap_or_else(|| json!({}));
            ensure!(b.is_object(), "expected a request object");
            let mut args = args.iter();
            if cmd != "run" && !args.as_slice().is_empty() {
                b["id"] = args.next().unwrap().clone().into();
            }
            while let Some(opt) = args.next() {
                let name = opt
                    .strip_prefix("--")
                    .context("expected an option")?
                    .replace('-', "_");
                b[&name] = match name.as_str() {
                    "cold" | "keep_going" | "measurement" | "full" => true.into(),
                    _ => {
                        let arg = args.next().context("missing option value")?;
                        match name.as_str() {
                            "issue" | "recipe_rev" => arg.parse::<u64>()?.into(),
                            "steps" => arg.split(',').collect::<Vec<_>>().into(),
                            "id" | "head" | "repo" | "purpose" | "unit" | "platform" | "arch"
                            | "host" | "base" | "step" | "bytes" | "for" => arg.clone().into(),
                            _ => bail!("unknown option {opt}"),
                        }
                    }
                };
            }
            if cmd == "run" && b["id"].is_null() {
                b["id"] = new_build_id().into();
            }
            check_build_id(b["id"].as_str().context("build id")?)?;
            let version = if matches!(cmd, "run" | "again") { 2 } else { 1 };
            let draft = Draft::new(format!("req.builder.{cmd}"), b).v(version);
            let reply = match h
                .request(draft, h.clock().now() + chrono::Duration::minutes(5))
                .await?
            {
                Answer::Reply(m) => Reply::of(&m.body).context("invalid reply")?.1,
                Answer::NoAnswer { id } => bail!("outcome unknown for {id}"),
            };
            ensure!(
                reply.state != State::Refused,
                "{}",
                reply.reason.unwrap_or_default()
            );
            let v = reply.value.unwrap_or_default();
            if let Some(id) = v["id"].as_str() {
                return Ok(Done::new(v.clone(), id));
            }
            if cmd == "log"
                && let Some(data) = v["data"].as_str()
            {
                return Ok(Done::new(
                    v.clone(),
                    String::from_utf8_lossy(&STANDARD.decode(data)?),
                ));
            }
            display(v)
        }
        _ => bail!("unknown build command"),
    }
}
#[derive(Debug, Default, Serialize)]
struct Stats {
    count: usize,
    median_ms: Option<f64>,
    p90_ms: Option<u64>,
    hosts: BTreeSet<String>,
}
fn summarize(runs: &[&Summary]) -> Stats {
    let mut times: Vec<_> = runs.iter().map(|r| r.wall_ms).collect();
    times.sort_unstable();
    let count = times.len();
    Stats {
        count,
        median_ms: (count > 0)
            .then(|| (times[(count - 1) / 2] as f64 + times[count / 2] as f64) / 2.0),
        // Nearest rank: ceil(0.9 * count), one-based.
        p90_ms: (count > 0).then(|| times[count - count / 10 - 1]),
        hosts: runs
            .iter()
            .map(|r| &r.host)
            .filter(|h| hgl_ai_kit::hub::is_seat(h))
            .cloned()
            .collect(),
    }
}
