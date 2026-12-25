//! Command front end. A run returns its accepted id. Results arrive on
//! the hub, including the note that starts the next turn.
use crate::{
    build::{check_build_id, new_build_id},
    lane::{Lane, Settings},
    lock::FileLock,
    service::{Tester, Worker, records, resources::IN_FORCE, way_out},
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{Stream, StreamExt, stream};
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply, Running, State, UtcClock,
    command::{self, Command, Ctx, Done},
    hub::nats::NatsHub,
    settings::{self, HubSettings},
    testing::player::Contracts,
    way::{self, SKIP, UNSKIP},
};
use serde_json::{Value, json};
use std::{sync::Arc, task::Poll};
pub struct Test;
/// What `--help` prints.
const HELP: &str = "\
hgl-ai test COMMAND [--json]
status RUN                                  a run, and the command that gets past its state
list [UNIT]                                 the runs
flakes [UNIT]                               how often each test gives another result
log RUN [--step STEP] [--bytes START-END]   the output of a step, at most 64 KiB, by default
                                            the end of the first step that did not pass.
                                            STEP@first: its first attempt
again RUN                                   run it again
run --repo REPO --build BUILD [--steps A,B] [--times N] [--keep-going]
                                            run the tests of a build
override                                    the ways past a stall
resources [HOST]                            the step figures in force, and what was refused
recipe FILE                                 read a tests.toml
health                                      check the settings of this host
serve                                       be this host's tester
A worker reads the logs of its own task alone.";
/// `test override` alone. `skip` and `unskip` are the kit's.
const WAYS: &str = "\
end RUN [--host HOST]    end it as not run; HOST: a tester that acts for one that is gone
fresh RUN [--host HOST]  run its tests again and replace its verdict; HOST: as for end
skip MESSAGE             set aside a message that the tester cannot get past
unskip MESSAGE           give it to the tester again
Each takes --reason TEXT [--thread THREAD] [--id ID].";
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
        if matches!(cmd.as_str(), "--help" | "-h") {
            return Ok(Done::new(json!({"help":HELP}), HELP));
        }
        if cmd == "override" && args.is_empty() && ctx.request.is_none() {
            let ways = [Tester::WAYS, &[SKIP, UNSKIP]].concat();
            return Ok(Done::new(json!(ways), WAYS));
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
        tokio::runtime::Runtime::new()?.block_on(async {
            if cmd != "serve" {
                // In a turn this is the turn's relay, and no setting is read.
                let hub = command::hub(ctx, || Ok(settings::load_from(&ctx.host_file()?, "hub")?))
                    .await?;
                return client(hub.as_ref(), cmd, args, ctx.request.clone()).await;
            }
            ensure!(args.is_empty(), "unexpected arguments");
            let path = ctx.host_file()?;
            let config: HubSettings = settings::load_from(&path, "hub")?;
            let credential = config.credential_path()?;
            let hub = NatsHub::connect(&config.url, &credential, Arc::new(UtcClock)).await?;
            let mut cfg: Settings = settings::load_from(&path, "tester")?;
            cfg.host_file = Some(path);
            serve(Arc::new(hub), cfg, stops()?).await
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
    stops: impl Stream<Item = ()> + Unpin,
) -> Result<Done> {
    serve_lane(h, cfg, stops, Lane::new).await
}
/// `serve`, with the lane that `lane` makes of the settings once `tester.lock` was tried.
pub(crate) async fn serve_lane(
    h: Arc<dyn Hub>,
    cfg: Settings,
    mut stops: impl Stream<Item = ()> + Unpin,
    lane: impl FnOnce(Settings) -> Result<Lane>,
) -> Result<Done> {
    let contracts = Contracts::built().map_err(anyhow::Error::msg)?;
    std::fs::create_dir_all(&cfg.root)?;
    let path = cfg.root.join("tester.lock");
    let mut lock = FileLock::try_lock(&path)?;
    let host = cfg.host.clone();
    let worker = Worker::new(lane(cfg)?);
    let served: Result<()> = async {
        let (hub, open) = if lock.is_some() {
            // A start waits for a cap that an earlier process left.
            tokio::select! {
                started = begin(&worker, &h) => started?,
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
            let take = async {
                lock = Some(FileLock::wait(path).await?);
                tracing::info!("the other tester has ended: taking work");
                begin(&worker, &h).await
            };
            let begun = tokio::select! {
                begun = take => begun,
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
    // Keep tester.lock until any work dispatched before the error has ended,
    // and a takeover that a stop interrupted.
    worker.shutdown().await;
    drop(lock);
    served?;
    display(json!({"stopped":true}))
}
/// Take work, with `tester.lock` held. The step figures come first, however long the hub
/// takes to give them, so that no queued run starts under those of the host file alone.
pub(crate) async fn begin(worker: &Worker, h: &Arc<dyn Hub>) -> Result<()> {
    // Before the host's row is written, which may be another host's.
    worker.check_identity(h.as_ref())?;
    worker.follow_figures(h.clone()).await;
    worker.start(h.clone()).await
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

/// What the operator says of the request of an override, beside its body.
#[derive(Debug, Default, PartialEq)]
struct Asked<'a> {
    /// The id of the request that is asked again.
    id: Option<&'a str>,
    /// The tester that is to act for the run's own.
    host: Option<&'a str>,
}

fn override_args(args: &[String], request: Option<Value>) -> Result<(Value, Asked<'_>)> {
    let mut asked = Asked::default();
    // A request file supplies the entire body. Only the envelope ID can
    // accompany it, so a retry preserves every field of the original ask.
    if let Some(body) = request {
        asked.id = match args {
            [] => None,
            [flag, value] if flag == "--id" => Some(override_id(value)?),
            _ => bail!("override --request FILE [--id ID]"),
        };
        return Ok((body, asked));
    }
    let [way, item, rest @ ..] = args else {
        bail!("override WAY ITEM --reason TEXT\n{WAYS}")
    };
    let mut b = json!({"way":way,"item":{"id":item}});
    let mut tail = rest;
    while let [flag, value, rest @ ..] = tail {
        match flag.as_str() {
            "--reason" => b["reason"] = value.clone().into(),
            "--thread" => b["thread"] = value.clone().into(),
            "--id" => {
                ensure!(asked.id.is_none(), "duplicate --id");
                asked.id = Some(override_id(value)?);
            }
            "--host" if matches!(way.as_str(), "end" | "fresh") => {
                ensure!(hgl_ai_kit::hub::is_host(value), "invalid --host");
                asked.host = Some(value);
            }
            _ => bail!("unexpected option {flag}"),
        }
        tail = rest;
    }
    ensure!(
        tail.is_empty() && b["reason"].as_str().is_some_and(|s| !s.trim().is_empty()),
        "override requires --reason"
    );
    Ok((b, asked))
}
/// The host of the run that `end` or `fresh` names. The kit passes no override
/// on, so it goes to the owner at once. The other ways are of a message. A run with no
/// record can be one that `fresh` promised, which any tester can look up. The request
/// `again` goes where it went first, by the kit's claim: that very request may have made
/// the record, and the kit takes one with another host for another request.
async fn override_host(h: &dyn Hub, body: &Value, again: Option<&str>) -> Result<Option<String>> {
    if !matches!(body["way"].as_str(), Some("end" | "fresh")) {
        return Ok(None);
    }
    if let Some(request) = again
        && let Some(claim) = h
            .doc_get(&format!("doc.tester.override-claim.{request}"))
            .await?
    {
        // The kit's own document: read it as its type, so that a change there is an error.
        let claim: hgl_ai_kit::Claim = serde_json::from_value(claim.value)
            .with_context(|| format!("override claim of {request} is not the kit's"))?;
        return Ok(claim.env["host"].as_str().map(str::to_owned));
    }
    let id = body["item"]["id"].as_str().context("missing run id")?;
    check_build_id(id)?;
    let run = h.doc_get(&format!("doc.tester.run.{id}")).await?;
    let Some(run) = run.map(|d| d.value) else {
        return Ok(None);
    };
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
        // By host: each tester writes its own.
        "resources" => {
            let names = match args {
                [] => h.doc_keys(IN_FORCE).await?,
                [host] if hgl_ai_kit::hub::is_host(host) => vec![format!("{IN_FORCE}{host}")],
                _ => bail!("resources [HOST]"),
            };
            let mut rows = Vec::new();
            for name in names {
                let doc = h.doc_get(&name).await?;
                rows.push(doc.with_context(|| format!("no {name}"))?.value);
            }
            display(rows.into())
        }
        "status" => {
            let id = args.first().context("status RUN")?;
            check_build_id(id)?;
            let mut r = h
                .doc_get(&format!("doc.tester.run.{id}"))
                .await?
                .context("unknown run")?
                .value;
            let s = serde_json::from_value(r.clone())?;
            let mut text = crate::summary::render(&s);
            if let Some(way) = way_out(&r) {
                text = format!("{}\nway out: {way}\n", text.trim_end());
                r["way_out"] = way.into();
            }
            Ok(Done::new(r, text))
        }
        "run" | "again" | "log" | "override" => {
            let (mut b, asked) = if cmd == "override" {
                override_args(args, request)?
            } else {
                (request.unwrap_or_else(|| json!({})), Asked::default())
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
            if let Some(id) = asked.id {
                draft = draft.id(id);
            }
            if let Some(host) = asked.host {
                draft = draft.host(host);
            } else if cmd == "override"
                && let Some(host) = override_host(h, &draft.body, asked.id).await?
            {
                draft = draft.host(host);
            }
            let (id, reply) = match h
                .request(draft, h.clock().now() + chrono::Duration::minutes(5))
                .await?
            {
                Answer::Reply(m) => Reply::of(&m.body).context("invalid reply")?,
                Answer::NoAnswer { id } if cmd == "override" => bail!(
                    "outcome unknown for {id}: ask again with --id {id}. If that tester will \
                     not come back, take it out of [tester.peers] on the host of another one, \
                     and send a new request with --host of that one"
                ),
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
    let first = |line: &str| line.split(' ').next().unwrap().to_owned();
    let shown: Vec<_> = done.text.lines().map(first).collect();
    assert_eq!(shown[..4], ways);
}

#[test]
fn help_reads_no_host_file_and_no_relay() {
    let dir = tempfile::tempdir().unwrap();
    for flag in ["--help", "-h"] {
        let ctx = Ctx {
            args: vec!["test".into(), flag.into()],
            host_file: Some(dir.path().join("missing.toml")),
            env: [("HGL_AI_RELAY".into(), "nothing".into())].into(),
            ..Ctx::default()
        };
        let done = Test.run(&ctx).unwrap();
        for command in ["status RUN", "log RUN [--step STEP]", "again RUN"] {
            assert!(done.text.contains(command), "{}", done.text);
        }
    }
}

#[cfg(test)]
mod in_a_turn {
    use super::*;
    use hgl_ai_kit::{
        ScriptedClock,
        hub::memory::{MemoryClient, MemoryHub},
        testing::relay::PlayedRelay,
    };

    const RUN: &str = "20261218-181500-6e7f80";

    /// A hub with the tester's rights and one run, and a controller's turn on it.
    async fn turn() -> (MemoryHub, ScriptedClock, MemoryClient, PlayedRelay) {
        let (hub, clock) = MemoryHub::scripted();
        let rights = include_str!("../../../contracts/tester/hub.toml");
        let mut rights: Value = toml::from_str(rights).unwrap();
        rights["per_host"] = true.into();
        hub.rights(&rights);
        hub.unit("bridge", "bridge", true);
        let run = include_str!(
            "../../../contracts/tester/doc.tester.run.v2.examples/ok/ready-from-built.json"
        );
        let mut run: Value = serde_json::from_str(run).unwrap();
        run["id"] = RUN.into();
        let tester = hub.connect("tester.test-a");
        let name = format!("doc.tester.run.{RUN}");
        tester.doc_create(&name, run).await.unwrap();
        let sends = [("req.tester.log", 1), ("req.tester.again", 1)];
        let bridge = Arc::new(hub.connect("bridge.host-a"));
        let relay = PlayedRelay::serve(bridge, "desk", "controller", &sends).await;
        (hub, clock, tester, relay.unwrap())
    }

    /// The command as the turn runs it. It has no host file.
    async fn run(relay: &PlayedRelay, args: &[&str]) -> Result<Done> {
        let words = ["test"].iter().chain(args);
        let ctx = Ctx {
            args: words.map(|a| (*a).to_owned()).collect(),
            host_file: Some("missing.toml".into()),
            env: relay.env(),
            ..Ctx::default()
        };
        let run = tokio::task::spawn_blocking(move || Test.run(&ctx));
        run.await.unwrap()
    }

    #[tokio::test]
    async fn a_command_gives_what_it_gives_on_the_hub() {
        let (hub, _clock, tester, relay) = turn().await;
        let mut requests = tester.requests("tester").await.unwrap();
        tokio::spawn(async move {
            while let Some(given) = requests.next().await {
                let given = given.unwrap();
                let m = given.message.clone().unwrap();
                let value = match m.env.kind.as_str() {
                    "req.tester.log" => json!({"data":STANDARD.encode("test unit ... ok\n")}),
                    _ => json!({"id":"20261218-181501-6e7f80"}),
                };
                let reply = Reply::value(value).body(&m.env.id);
                tester.answer(&m, reply).await.unwrap();
                given.ack().await.unwrap();
            }
        });
        let operator = hub.connect("operator");
        for args in [
            &["status", RUN][..],
            &["list"],
            &["list", "builder"],
            &["log", RUN, "--step", "unit"],
            &["again", RUN],
        ] {
            let given: Vec<_> = args[1..].iter().map(|a| (*a).to_owned()).collect();
            let on_the_hub = client(&operator, args[0], &given, None).await.unwrap();
            // An empty list is `[]`.
            assert!(on_the_hub.text.len() > 2, "{args:?}");
            let before = relay.exchanges().len();
            assert_eq!(run(&relay, args).await.unwrap(), on_the_hub, "{args:?}");
            assert!(relay.exchanges().len() > before, "{args:?}");
        }
    }

    #[tokio::test]
    async fn an_again_with_no_answer_names_its_request() {
        let (_hub, clock, tester, relay) = turn().await;
        let mut requests = tester.requests("tester").await.unwrap();
        let taken = async {
            let given = requests.next().await.unwrap().unwrap();
            let id = given.message.as_ref().unwrap().env.id.clone();
            given.ack().await.unwrap();
            clock.advance(chrono::Duration::minutes(5));
            id
        };
        let (lost, id) = tokio::join!(run(&relay, &["again", RUN]), taken);
        let lost = lost.unwrap_err().to_string();
        assert_eq!(lost, format!("outcome unknown for {id}"));
    }
}

#[test]
fn an_override_can_name_the_tester_that_acts() {
    let parse = |args: &str| {
        let args: Vec<_> = args.split(' ').map(str::to_owned).collect();
        let (b, asked) = override_args(&args, None)?;
        Ok::<_, anyhow::Error>((
            b,
            asked.id.map(str::to_owned),
            asked.host.map(str::to_owned),
        ))
    };
    let run = "20261218-181500-6e7f80";
    let (b, id, host) = parse(&format!("end {run} --host test-b --reason gone --id o-1")).unwrap();
    assert_eq!(b, json!({"way":"end","item":{"id":run},"reason":"gone"}));
    assert_eq!(
        (id.as_deref(), host.as_deref()),
        (Some("o-1"), Some("test-b"))
    );
    assert!(parse(&format!("end {run} --host Test --reason gone")).is_err());
    assert!(parse("skip m-1 --host test-b --reason gone").is_err());
}

/// hgl-ai#4458: the first request made the record of a run that `fresh` had promised.
#[tokio::test(start_paused = true)]
async fn an_override_asked_again_goes_where_it_went_first() {
    let run = "20261218-181500-6e7f80";
    for (before, first) in [(None, None), (Some("test-z"), Some("test-z"))] {
        let (hub, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.only("req.tester.override", &["operator"]);
        let (operator, tester) = (hub.connect("operator"), hub.connect("tester"));
        let record = |host: &str| json!({"id":run,"host":host});
        let name = format!("doc.tester.run.{run}");
        if let Some(host) = before {
            tester.doc_create(&name, record(host)).await.unwrap();
        }
        let mut requests = tester.requests("tester").await.unwrap();
        let mut args = ["end", run, "--reason", "gone"].map(String::from).to_vec();
        let mut sent = Vec::new();
        for _ in 0..2 {
            let given = args.clone();
            let ask = client(&operator, "override", &given, None);
            let take = async {
                let given = requests.next().await.unwrap().unwrap();
                let request = given.message.clone().unwrap();
                given.ack().await.unwrap();
                clock.advance(chrono::Duration::minutes(5));
                request
            };
            tokio::pin!(ask);
            let request = tokio::select! {
                biased;
                done = &mut ask => panic!("no request was given: {done:?}"),
                request = take => request,
            };
            let lost = ask.await.unwrap_err().to_string();
            assert!(lost.contains(&format!("--id {}", request.env.id)), "{lost}");
            if sent.is_empty() {
                let claim = hgl_ai_kit::Claim {
                    request: request.env.id.clone(),
                    by: request.env.sender.clone(),
                    way: Some("end".into()),
                    env: request.env.fixed(),
                    body: request.body.clone(),
                    event: format!("{}-event", request.env.id),
                    refusal: None,
                    acts: false,
                    published: false,
                };
                let claim = serde_json::to_value(claim).unwrap();
                let claimed = format!("doc.tester.override-claim.{}", request.env.id);
                tester.doc_create(&claimed, claim).await.unwrap();
                if before.is_none() {
                    tester.doc_create(&name, record("test-z")).await.unwrap();
                }
                args.extend(["--id".into(), request.env.id.clone()]);
            }
            sent.push(request.env);
        }
        assert_eq!(sent[0].host.as_deref(), first);
        // The kit binds the request to these.
        assert_eq!(sent[0].fixed(), sent[1].fixed());
    }
}

/// hgl-ai#4562: a claim that is not the kit's type is an error. Read by field names it
/// gave no host, and the retry went out as another request, which the kit refuses.
#[tokio::test]
async fn a_claim_that_is_not_the_kits_is_an_error_and_no_other_request() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let tester = hub.connect("tester");
    let again = "20261218-181500-6e7f81";
    let name = format!("doc.tester.override-claim.{again}");
    tester
        .doc_create(&name, json!({"env":{"host":"test-b"},"body":{}}))
        .await
        .unwrap();
    let body = json!({"way":"end","item":{"id":"20261218-181500-6e7f80"},"reason":"gone"});
    let e = override_host(&tester, &body, Some(again))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("not the kit's"), "{e}");
}

#[tokio::test]
async fn status_names_the_command_that_gets_past_the_state() {
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    let tester = hub.connect("tester");
    let run = include_str!(
        "../../../contracts/tester/doc.tester.run.v2.examples/ok/ready-from-built.json"
    );
    let first = "20261218-181500-000000";
    let waits = format!("waits for test run {first} of the same build");
    for (n, (edit, way)) in [
        (
            json!({"status":"running"}),
            Some("override end 20261218-181500-000000"),
        ),
        (
            json!({"status":"queued"}),
            Some("override end 20261218-181500-000001"),
        ),
        (
            json!({"status":"queued","reason":waits}),
            Some("override end 20261218-181500-000000"),
        ),
        (
            json!({"status":"not-run"}),
            Some("again 20261218-181500-000003"),
        ),
        (
            json!({"status":"fail"}),
            Some("override fresh 20261218-181500-000004"),
        ),
        (
            json!({"status":"fail","replaced":{"by":first}}),
            Some("again 20261218-181500-000005"),
        ),
        (json!({"status":"pass"}), None),
    ]
    .into_iter()
    .enumerate()
    {
        let mut row: Value = serde_json::from_str(run).unwrap();
        let id = format!("20261218-181500-00000{n}");
        row["id"] = id.clone().into();
        for (k, v) in edit.as_object().unwrap() {
            row[k] = v.clone();
        }
        let name = format!("doc.tester.run.{id}");
        tester.doc_create(&name, row).await.unwrap();
        let shown = client(&tester, "status", &[id], None).await.unwrap();
        let said = shown.value["way_out"].as_str();
        assert_eq!(said.is_some(), way.is_some(), "{edit}");
        if let (Some(said), Some(way)) = (said, way) {
            assert!(
                said.starts_with(&format!("hgl-ai test {way}")),
                "{edit}: {said}"
            );
            assert!(shown.text.ends_with(&format!("\nway out: {said}\n")));
        }
    }
}
