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
    fn checks(&self, ctx: &Ctx) -> Vec<hgl_ai_kit::Check> {
        use hgl_ai_kit::Check;
        match ctx
            .host_file()
            .and_then(|p| Ok(settings::load_from::<Settings>(&p, "builder")?))
        {
            Ok(cfg)
                if cfg.root.is_dir()
                    && (cfg.remote.is_some() || cfg.tree.is_file() && cfg.checks.is_file()) =>
            {
                vec![Check::ok("builder", cfg.host)]
            }
            _ => vec![Check::fail(
                "builder",
                "missing builder settings or programs",
                "check builder root, tree and checks",
            )],
        }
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
        if cmd == "health" {
            let checks = self.checks(ctx);
            let value = hgl_ai_kit::way::health(self.unit(), self.version(), &checks);
            if hgl_ai_kit::way::any_fail(&checks) {
                return Err(hgl_ai_kit::command::WithValue::new(
                    anyhow::anyhow!("a check failed"),
                    value,
                )
                .into());
            }
            return display(value);
        }
        let path = ctx.host_file()?;
        let config: HubSettings = settings::load_from(&path, "hub")?;
        tokio::runtime::Runtime::new()?.block_on(async {
            if matches!(cmd.as_str(), "drain" | "resume" | "handover" | "retire") {
                ensure!(args.is_empty(), "unexpected arguments");
                let cfg: Settings = settings::load_from(&path, "builder")?;
                return control_client(&cfg.root, cmd).await;
            }
            let hub = Arc::new(
                NatsHub::connect(&config.url, &config.credential_path()?, Arc::new(UtcClock))
                    .await?,
            );
            match cmd.as_str() {
                "serve" | "shell" => {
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
        let lane = Lane::for_shell(cfg).await?;
        ensure!(
            !matches!(d.value["status"].as_str(), Some("running" | "queued")),
            "build in progress"
        );
        // The shell owns its own tree user. A restart can free a
        // crashed shell without releasing a still-live one.
        let user = new_build_id();
        let marker = lane.shell_marker(&user)?;
        let _held = crate::lock::FileLock::lock(&marker)?;
        let mut record = d.value;
        record["id"] = user.clone().into();
        let result = (|| -> Result<_> {
            let (ws, _) = lane.take(&record)?;
            Ok(lane.exec.shell(&ws, &crate::driver::build_env(id, &ws))?)
        })();
        lane.free_owned(&user)?;
        std::fs::remove_file(marker)?;
        let status = result?;
        ensure!(status == 0, "shell exited {status}");
        return display(Value::Null);
    }
    ensure!(cmd == "serve" && args.is_empty(), "unexpected arguments");
    let key = format!("doc.builder.control.{}", cfg.host);
    let contracts =
        Contracts::open(std::slice::from_ref(&cfg.contracts)).map_err(anyhow::Error::msg)?;
    std::fs::create_dir_all(&cfg.root)?;
    let _lock = crate::lock::FileLock::try_lock(&cfg.root.join("builder.lock"))?
        .context("already serving")?;
    let listener = control_listener(&cfg.root)?;
    let host = cfg.host.clone();
    let lane = Lane::new(cfg).await?;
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
        .boot(h.clock().now(), Some(&host))
        .start(Builder::new(contracts, worker.clone()))
        .await?;
    let served: Result<()> = async {
        use futures::StreamExt;
        let mut control = h.doc_watch(&key).await?;
        loop {
            tokio::select! {
                result = &mut ownership => { result??; break }
                signal = tokio::signal::ctrl_c() => { signal?; break }
                peer = listener.accept() => {
                    let (peer, _) = peer?;
                    if let Err(e) = serve_control(h.as_ref(), &key, peer).await {
                        tracing::warn!(%e, "builder control refused");
                    }
                }
                update = control.next() => {
                    let d = update.context("control stream ended")??;
                    if d.value["state"] == "handover" || d.value["state"] == "retired" {
                        break
                    }
                }
            }
        }
        Ok(())
    }
    .await;
    let stopped = running.stop().await;
    worker.quiesce();
    worker.drained().await;
    ownership.abort();
    worker.shutdown_remote().await;
    served?;
    stopped?;
    display(json!({"stopped":true}))
}
// No operator writes a builder document. Local controls use the
// service's private socket and the service performs the revision check.
fn control_listener(root: &std::path::Path) -> Result<tokio::net::UnixListener> {
    use std::os::unix::fs::PermissionsExt;
    let dir = root.join("control");
    std::fs::create_dir_all(&dir)?;
    ensure!(
        dir.symlink_metadata()?.is_dir(),
        "invalid control directory"
    );
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let path = dir.join("socket");
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    Ok(tokio::net::UnixListener::bind(path)?)
}
const MODES: [(&str, &str); 4] = [
    ("drain", "draining"),
    ("resume", "active"),
    ("retire", "retired"),
    ("handover", "handover"),
];
async fn control_client(root: &std::path::Path, cmd: &str) -> Result<Done> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let index = MODES
        .iter()
        .position(|(c, _)| *c == cmd)
        .context("unknown control")?;
    let mut peer = tokio::net::UnixStream::connect(root.join("control/socket")).await?;
    peer.write_u8(index as u8).await?;
    ensure!(peer.read_u8().await? == 1, "control refused");
    display(json!({"state":MODES[index].1}))
}
async fn serve_control(h: &dyn Hub, key: &str, mut peer: tokio::net::UnixStream) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let index = tokio::time::timeout(std::time::Duration::from_secs(10), peer.read_u8()).await??;
    let (_, mode) = MODES.get(index as usize).context("unknown control")?;
    let value = json!({"state":mode});
    match h.doc_get(key).await? {
        Some(d) => h.doc_update(key, value, d.revision).await?,
        None => h.doc_create(key, value).await?,
    };
    peer.write_u8(1).await?;
    Ok(())
}
fn override_body(args: &[String]) -> Result<Value> {
    let [way, id, rest @ ..] = args else {
        bail!("override WAY ITEM --reason REASON")
    };
    let mut b = json!({"way":way,"item":{"id":id}});
    if way == "tree-remove" {
        b["item"]["host"] = id.split_once('=').context("expected place key")?.0.into();
    }
    let mut tail = rest;
    if way == "without"
        && let [value, rest @ ..] = tail
        && !value.starts_with("--")
    {
        b["value"] = value.clone().into();
        tail = rest;
    }
    while let [flag, value, rest @ ..] = tail {
        match flag.as_str() {
            "--reason" => b["reason"] = value.clone().into(),
            "--value" => b["value"] = value.clone().into(),
            _ => bail!("unexpected option {flag}"),
        }
        tail = rest;
    }
    ensure!(
        tail.is_empty() && b["reason"].as_str().is_some_and(|s| !s.trim().is_empty()),
        "override requires --reason"
    );
    Ok(b)
}
async fn client(h: &dyn Hub, cmd: &str, args: &[String], request: Option<Value>) -> Result<Done> {
    let (cmd, request) = if cmd == "recipe" {
        let [activate, unit] = args else {
            bail!("recipe activate UNIT")
        };
        ensure!(activate == "activate", "recipe activate UNIT");
        (
            "override",
            Some(
                json!({"way":"recipe","item":{"id":unit},"reason":"operator requested activation of the landed recipe"}),
            ),
        )
    } else if cmd == "override" && !args.is_empty() {
        ("override", Some(override_body(args)?))
    } else {
        (cmd, request)
    };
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
                r["status"] == "pass"
                    && r["reused"].is_null()
                    && r["replaced"].is_null()
                    && r["without"].is_null()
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
        "run" | "again" | "log" | "artifact" | "override" => {
            let mut b = request.unwrap_or_else(|| json!({}));
            ensure!(b.is_object(), "expected a request object");
            let mut args = if cmd == "override" {
                [].iter()
            } else {
                args.iter()
            };
            if !matches!(cmd, "run" | "override")
                && args
                    .as_slice()
                    .first()
                    .is_some_and(|s| !s.starts_with("--"))
            {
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
            if cmd != "override" {
                check_build_id(b["id"].as_str().context("build id")?)?;
            }
            let version = if matches!(cmd, "run" | "again" | "override") {
                2
            } else {
                1
            };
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

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn operator_ways_use_the_request_shape() {
        let parse =
            |args: &[&str]| override_body(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let b = parse(&["tree-remove", "host-a=demo=7", "--reason", "done"]).unwrap();
        assert_eq!(b["item"], json!({"id":"host-a=demo=7","host":"host-a"}));
        let b = parse(&[
            "without",
            "20261218-160000-7a6b5c",
            "lint",
            "--reason",
            "broken lint",
        ])
        .unwrap();
        assert_eq!(b["value"], "lint");
        assert!(parse(&["fresh", "20261218-160000-7a6b5c"]).is_err());
    }
}
