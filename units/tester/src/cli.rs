//! Command front end. A run returns its accepted id. Results arrive on
//! the hub, including the note that starts the next turn.
use crate::{
    build::{check_build_id, new_build_id},
    lane::{Lane, Settings},
    lock::FileLock,
    service::{Tester, Worker, records},
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{Stream, StreamExt, stream};
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply, Running, State, UtcClock,
    command::{Command, Ctx, Done},
    hub::nats::NatsHub,
    settings::{self, HubSettings},
    testing::player::Contracts,
    way::{self, SKIP, UNSKIP},
};
use serde_json::{Value, json};
use std::{sync::Arc, task::Poll};
pub struct Test;
impl Command for Test {
    fn unit(&self) -> &str {
        "tester"
    }
    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }
    fn checks(&self, ctx: &Ctx) -> Vec<hgl_ai_kit::Check> {
        use hgl_ai_kit::Check;
        match ctx
            .host_file()
            .and_then(|p| Ok(settings::load_from::<Settings>(&p, "tester")?))
        {
            Ok(cfg) if cfg.root.is_dir() => {
                vec![Check::ok("tester", cfg.host)]
            }
            _ => vec![Check::fail(
                "tester",
                "missing tester settings or root",
                "check tester root",
            )],
        }
    }
    fn run(&self, ctx: &Ctx) -> Result<Done> {
        let mut args = ctx.args.as_slice();
        if matches!(args.first().map(String::as_str), Some("test")) {
            args = &args[1..];
        }
        let (cmd, args) = args.split_first().context("expected test command")?;
        if cmd == "override" && args.is_empty() && ctx.request.is_none() {
            let ways = [Tester::WAYS, &[SKIP, UNSKIP]].concat();
            return Ok(Done::new(json!(ways), ways.join("\n")));
        }
        if cmd == "recipe" && args.len() == 1 {
            let r = crate::Recipe::parse(&crate::recipe::read(args[0].as_ref())?)?;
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
            let hub = Arc::new(
                NatsHub::connect(&config.url, &config.credential_path()?, Arc::new(UtcClock))
                    .await?,
            );
            match cmd.as_str() {
                "serve" => {
                    ensure!(args.is_empty(), "unexpected arguments");
                    let mut cfg: Settings = settings::load_from(&path, "tester")?;
                    cfg.host_file = Some(path);
                    serve(hub, cfg, stops()?).await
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
/// SIGTERM, as from the service manager, and SIGINT. Each one is a stop.
fn stops() -> Result<impl Stream<Item = ()> + Unpin> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    Ok(stream::poll_fn(move |cx| {
        match term.poll_recv(cx).is_ready() || int.poll_recv(cx).is_ready() {
            true => Poll::Ready(Some(())),
            false => Poll::Pending,
        }
    }))
}
/// Serve until the first of `stops`. Then no test starts, and those that run
/// finish. The second one ends them. While another tester has `tester.lock`,
/// this one is a standby.
pub(crate) async fn serve(
    h: Arc<dyn Hub>,
    cfg: Settings,
    mut stops: impl Stream<Item = ()> + Unpin,
) -> Result<Done> {
    let contracts =
        Contracts::open(std::slice::from_ref(&cfg.contracts)).map_err(anyhow::Error::msg)?;
    std::fs::create_dir_all(&cfg.root)?;
    let path = cfg.root.join("tester.lock");
    let mut lock = FileLock::try_lock(&path)?;
    let host = cfg.host.clone();
    let worker = Worker::new(Lane::new(cfg)?);
    let served: Result<()> = async {
        let (hub, open) = if lock.is_some() {
            // A start waits for a cap that an earlier process left.
            tokio::select! {
                started = worker.start(h.clone()) => started?,
                Some(()) = stops.next() => return Ok(()),
            }
            (h.clone(), None)
        } else {
            tracing::info!("standby: another tester has tester.lock");
            let (hub, open) = worker.standby(h.clone())?;
            (hub, Some(open))
        };
        let mut service =
            Tester::service(hub).boot(way::boot().context("cannot read boot")?, Some(&host));
        // The kit reads the id itself only where the unit gives no boot.
        if let Some(id) = way::boot_id() {
            service = service.boot_id(&id);
        }
        let mut running = service
            .start(Tester::new(contracts, worker.clone()))
            .await?;
        if let Some(open) = open {
            let begin = async {
                lock = Some(FileLock::wait(path).await?);
                tracing::info!("the other tester has ended: taking work");
                worker.start(h.clone()).await
            };
            let begun = tokio::select! {
                begun = begin => begun,
                _ = running.wait(|_| false) => return Ok(running.join().await?),
                Some(()) = stops.next() => return Ok(running.stop().await?),
            };
            if begun.is_err() {
                let _ = running.stop().await;
                return begun;
            }
            open.send_replace(true);
        }
        tokio::select! {
            // Closing the runner's status channel wakes this wait.
            _ = running.wait(|_| false) => running.join().await?,
            Some(()) = stops.next() => finish(&worker, running, &mut stops).await?,
        }
        Ok(())
    }
    .await;
    // Keep tester.lock until any work dispatched before the error has ended.
    worker.shutdown().await;
    drop(lock);
    served?;
    display(json!({"stopped":true}))
}
/// Take no more messages and begin no more runs, and wait for those that run.
async fn finish(
    worker: &Worker,
    running: Running,
    stops: &mut (impl Stream<Item = ()> + Unpin),
) -> Result<()> {
    worker.quiesce();
    tracing::info!("stopping: no new test starts, a second signal ends those that run");
    let again = async {
        if stops.next().await.is_none() {
            std::future::pending().await
        }
    };
    tokio::pin!(again);
    let Some(stopped) = running.stop_unless(&mut again).await else {
        return Ok(());
    };
    // Say so now: the exit waits for the runs.
    if let Err(error) = &stopped {
        tracing::error!(%error, "the service failed as it stopped");
    }
    let left = worker.at_work();
    if !left.is_empty() {
        tracing::info!(runs = %left.join(" "), "the exit waits for these");
    }
    tokio::select! {
        biased;
        () = worker.drained() => {}
        () = &mut again => tracing::warn!("stopped again: ending what still runs"),
    }
    Ok(stopped?)
}
fn override_id(value: &str) -> Result<&str> {
    ensure!(hgl_ai_kit::hub::is_id(value), "invalid request id");
    Ok(value)
}

fn override_args(args: &[String], request: Option<Value>) -> Result<(Value, Option<&str>)> {
    // A request file supplies the entire body. Only the envelope ID can
    // accompany it, so a retry preserves every field of the original ask.
    if let Some(body) = request {
        let id = match args {
            [] => None,
            [flag, value] if flag == "--id" => Some(override_id(value)?),
            _ => bail!("override --request FILE [--id ID]"),
        };
        return Ok((body, id));
    }
    let [way, item, rest @ ..] = args else {
        bail!("override WAY ITEM --reason REASON [--thread THREAD] [--id ID]")
    };
    let mut b = json!({"way":way,"item":{"id":item}});
    let mut request_id = None;
    let mut tail = rest;
    while let [flag, value, rest @ ..] = tail {
        match flag.as_str() {
            "--reason" => b["reason"] = value.clone().into(),
            "--thread" => b["thread"] = value.clone().into(),
            "--id" => {
                ensure!(request_id.is_none(), "duplicate --id");
                request_id = Some(override_id(value)?);
            }
            _ => bail!("unexpected option {flag}"),
        }
        tail = rest;
    }
    ensure!(
        tail.is_empty() && b["reason"].as_str().is_some_and(|s| !s.trim().is_empty()),
        "override requires --reason"
    );
    Ok((b, request_id))
}
/// The host of the run that `end` or `fresh` names. The kit passes no override
/// on, so it goes to the owner at once. The other ways are of a message.
async fn override_host(h: &dyn Hub, body: &Value) -> Result<Option<String>> {
    if !matches!(body["way"].as_str(), Some("end" | "fresh")) {
        return Ok(None);
    }
    let id = body["item"]["id"].as_str().context("missing run id")?;
    check_build_id(id)?;
    let run = h.doc_get(&format!("doc.tester.run.{id}")).await?;
    let run = run.context("unknown run")?.value;
    let host = run["host"].as_str().context("run names no host")?;
    ensure!(hgl_ai_kit::hub::is_host(host), "run names no valid host");
    Ok(Some(host.to_owned()))
}
pub(crate) async fn client(
    h: &dyn Hub,
    cmd: &str,
    args: &[String],
    request: Option<Value>,
) -> Result<Done> {
    match cmd {
        "list" | "flakes" => {
            let mut rows = records(h).await?;
            if let Some(unit) = args.first() {
                rows.retain(|r| r["unit"] == unit.as_str())
            }
            if cmd == "flakes" {
                return display(crate::flakes::rates(rows, h.clock().now())?);
            }
            display(rows.into())
        }
        "status" => {
            let id = args.first().context("status RUN")?;
            check_build_id(id)?;
            let r = h
                .doc_get(&format!("doc.tester.run.{id}"))
                .await?
                .context("unknown run")?
                .value;
            let s = serde_json::from_value(r.clone())?;
            Ok(Done::new(r, crate::summary::render(&s)))
        }
        "run" | "again" | "log" | "override" => {
            let (mut b, request_id) = if cmd == "override" {
                override_args(args, request)?
            } else {
                (request.unwrap_or_else(|| json!({})), None)
            };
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
                    "keep_going" => true.into(),
                    _ => {
                        let arg = args.next().context("missing option value")?;
                        match name.as_str() {
                            "times" => arg.parse::<u64>()?.into(),
                            "steps" => arg.split(',').collect::<Vec<_>>().into(),
                            "id" | "build" | "repo" | "purpose" | "kind" | "worktree_trigger"
                            | "step" | "bytes" => arg.clone().into(),
                            _ => bail!("unknown option {opt}"),
                        }
                    }
                };
            }
            if cmd == "run" && b["kind"].is_null() {
                b["kind"] = "custom".into()
            }
            if cmd == "run" && b["id"].is_null() {
                b["id"] = new_build_id().into();
            }
            if cmd != "override" {
                check_build_id(b["id"].as_str().context("run id")?)?;
            }
            let version = if cmd == "override" { 2 } else { 1 };
            let mut draft = Draft::new(format!("req.tester.{cmd}"), b).v(version);
            if let Some(id) = request_id {
                draft = draft.id(id);
            }
            if cmd == "override"
                && let Some(host) = override_host(h, &draft.body).await?
            {
                draft = draft.host(host);
            }
            let (id, reply) = match h
                .request(draft, h.clock().now() + chrono::Duration::minutes(5))
                .await?
            {
                Answer::Reply(m) => Reply::of(&m.body).context("invalid reply")?,
                Answer::NoAnswer { id } => bail!("outcome unknown for {id}"),
            };
            ensure!(
                reply.state != State::Refused,
                "{}",
                reply.reason.unwrap_or_default()
            );
            if cmd == "override" {
                return display(reply.body(&id));
            }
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
        _ => bail!("unknown test command"),
    }
}

#[test]
fn bare_override_lists_ways_without_a_hub() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = Ctx {
        args: vec!["test".into(), "override".into()],
        host_file: Some(dir.path().join("missing.toml")),
        ..Ctx::default()
    };
    let done = Test.run(&ctx).unwrap();
    let ways = ["end", "fresh", "skip", "unskip"];
    assert_eq!(done.value, json!(ways));
    assert_eq!(done.text.lines().collect::<Vec<_>>(), ways);
}
