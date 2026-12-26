//! Command front end. A run returns its accepted id. Results arrive on
//! the hub, including the note that starts the next turn.
use crate::{
    build::{BuildStatus, Platform, Summary, check_build_id, check_repo, new_build_id},
    lane::{Lane, Settings},
    recipe::unit_ok,
    render::{self, SpeedRow},
    service::{
        Builder, CLAIMS, Worker, check_identity, claim_doc, follow_waits, records,
        resources::IN_FORCE, restore_waits, saved_host, stand_in, standby, waits_doc,
    },
    waits::Live,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures::{Stream, StreamExt, stream};
use hgl_ai_kit::{
    Answer, Draft, Hub, HubError, Reply, Running, State, UtcClock,
    command::{Command, Ctx, Done, Usage},
    hub::nats::NatsHub,
    settings::{self, HubSettings},
    testing::player::Contracts,
    way,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    task::Poll,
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
                let mut checks = vec![Check::ok("builder", cfg.host)];
                if cfg!(target_os = "macos") && cfg.remote.is_none() {
                    checks.push(match crate::cache::apple::find() {
                        Ok(tools) => Check::ok("compiler", tools.root.display().to_string()),
                        Err(why) => Check::fail("compiler", why, crate::cache::apple::REPAIR),
                    });
                }
                checks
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
        if matches!(cmd.as_str(), "--help" | "-h") {
            return Ok(Done::new(json!({"help":HELP}), HELP));
        }
        if cmd == "recipe" && args.len() == 1 {
            let r = crate::Recipe::parse(&std::fs::read_to_string(&args[0])?)?;
            return display(serde_json::to_value(r)?);
        }
        if cmd == "health" {
            let checks = self.checks(ctx);
            let value = way::health(self.unit(), self.version(), &checks);
            if way::any_fail(&checks) {
                return Err(hgl_ai_kit::command::WithValue::new(
                    anyhow::anyhow!("a check failed"),
                    value,
                )
                .into());
            }
            return display(value);
        }
        if cmd == "list" {
            Filter::parse(args)?;
        }
        let own_identity = matches!(
            cmd.as_str(),
            "serve" | "shell" | "drain" | "resume" | "handover" | "retire" | "waits"
        );
        tokio::runtime::Runtime::new()?.block_on(async {
            if !own_identity {
                // In a turn this is the turn's relay, and no host file is read.
                let hub = hgl_ai_kit::command::hub(ctx, || {
                    Ok(settings::load_from(&ctx.host_file()?, "hub")?)
                })
                .await?;
                return client(hub.as_ref(), cmd, args, ctx.request.clone()).await;
            }
            let path = ctx.host_file()?;
            let config: HubSettings = settings::load_from(&path, "hub")?;
            let hub = Arc::new(
                NatsHub::connect(&config.url, &config.credential_path()?, Arc::new(UtcClock))
                    .await?,
            );
            match cmd.as_str() {
                "drain" | "resume" | "handover" | "retire" => {
                    let cfg: Settings = settings::load_from(&path, "builder")?;
                    control(hub.as_ref(), control_host(&cfg, cmd, args)?, cmd).await
                }
                "waits" => {
                    let cfg: Settings = settings::load_from(&path, "builder")?;
                    waits(hub.as_ref(), &cfg.host, args).await
                }
                _ => {
                    let mut cfg: Settings = settings::load_from(&path, "builder")?;
                    cfg.waits = Live::of(path);
                    match cmd.as_str() {
                        "shell" => shell(hub, cfg, args).await,
                        _ => {
                            ensure!(args.is_empty(), "unexpected arguments");
                            serve(hub, cfg, stops()?).await
                        }
                    }
                }
            }
        })
    }
}
const HELP: &str = "\
hgl-ai build COMMAND
run --request FILE                     ask for a build
again BUILD                            ask again for a build that did not run
status BUILD                           its record, and the command that gets past its state
list [UNIT] [--repo REPO] [--status STATUS] [--platform PLATFORM]
     [--host HOST] [--purpose PURPOSE] [--limit N]
                                       the builds; with --limit the N newest, newest first
speed [UNIT] [--repo REPO] [--unit UNIT] [--platform PLATFORM] [--limit N]
                                       times of passed builds; with --limit the N newest
log BUILD [--step STEP] [--bytes FROM-TO]  the log of a step, first of one that failed
artifact BUILD --step PATH [--bytes FROM-TO]  a part of an artifact
resources [HOST]                       the step figures in force
override [WAY ITEM --reason TEXT]      get past a stall; alone it lists the ways
recipe FILE                            check a recipe file
recipe activate UNIT [--repo REPO] [--host HOST]  take the unit's recipe from main now
health                                 check the settings
On a builder's host:
shell BUILD                            a shell in the place of a build
waits [--host HOST]                    the waits in force
serve | handover                       run the builder; hand over to its successor
drain | resume | retire [--host HOST]  set the state of a builder
Each takes --json and --host-file FILE.";
fn display(value: Value) -> Result<Done> {
    let text = serde_json::to_string_pretty(&value)?;
    Ok(Done::new(value, text))
}
async fn shell(h: Arc<dyn Hub>, cfg: Settings, args: &[String]) -> Result<Done> {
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
    let (marker, _held) = lane.hold_shell_marker(&user)?;
    let mut record = d.value;
    record["id"] = user.clone().into();
    let result = (|| -> Result<_> {
        let (ws, _) = lane.take(&record, &Default::default())?;
        Ok(lane.exec.shell(&ws, &crate::driver::build_env(id, &ws))?)
    })();
    lane.follow_owner()?;
    // The builder frees what the marker still names.
    if lane.free_owned(&user)? {
        std::fs::remove_file(marker)?;
    }
    let status = result?;
    ensure!(status == 0, "shell exited {status}");
    display(Value::Null)
}
/// SIGTERM, as from the service manager, and SIGINT. Each one is a stop, also one that came
/// before this is awaited.
fn stops() -> Result<impl Stream<Item = ()> + Unpin + Send + 'static> {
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
/// The first stop starts no more builds, and those that run finish. The second one ends them.
async fn obey(worker: Worker, mut stops: impl Stream<Item = ()> + Unpin) {
    if stops.next().await.is_none() {
        return;
    }
    tracing::info!("stopping: no new build starts, a second signal ends those that run");
    worker.close();
    if stops.next().await.is_some() {
        tracing::warn!("stopped again: ending the builds that run");
        worker.end_running();
    }
}
/// Only the successor holding the service lock consumes a handover.
async fn clear_handover(h: &dyn Hub, key: &str) -> Result<()> {
    if let Some(d) = h.doc_get(key).await?
        && d.value["state"] == "handover"
    {
        let active = json!({"state":"active"});
        h.doc_update(key, active, d.revision).await?;
    }
    Ok(())
}
/// Serve until the first of `stops`, a handover or a failure, and then until the last
/// build that runs has ended. While another builder has `builder.lock`, this one is a
/// standby.
pub(crate) async fn serve(
    h: Arc<dyn Hub>,
    cfg: Settings,
    mut stops: impl Stream<Item = ()> + Unpin + Send + 'static,
) -> Result<Done> {
    let key = format!("doc.builder.control.{}", cfg.host);
    // Its own, so that an old and a new builder on one host each read theirs.
    let contracts = Contracts::built().map_err(anyhow::Error::msg)?;
    // Deploy takes a new version only from an `up` with the boot that its agent read.
    let boot = way::boot().context("cannot read boot")?;
    std::fs::create_dir_all(&cfg.root)?;
    let path = cfg.root.join("builder.lock");
    let lock = crate::lock::FileLock::try_lock(&path)?;
    check_identity(h.as_ref(), &cfg)?;
    let (host, waits) = (cfg.host.clone(), cfg.waits.clone());
    // Before the service starts, which can be given a request to return at once.
    restore_waits(h.as_ref(), &host, &waits).await?;
    if lock.is_some() {
        // Before `up` goes out, so a handover ordered after this start is not consumed.
        clear_handover(h.as_ref(), &key).await?;
    } else {
        tracing::info!("standby: another builder has builder.lock");
    }
    let (hub, open) = standby::hub(h.clone(), waits.clone(), lock.is_some());
    let unit = standby::Late::new(lock.is_some());
    let start = || {
        Builder::service(hub.clone())
            .boot(boot, Some(&host))
            .start(unit.clone())
    };
    // Health is answered during startup too, before the lane reads the working copies
    // (hgl-ai#5257). Other requests are returned and no event is taken until it finishes.
    let mut running = Some(start().await?);
    // Nothing of the lane is touched without the lock, not even its connection.
    let clock = h.clock();
    let begun = {
        let begin = async {
            let lock = match lock {
                Some(lock) => lock,
                None => {
                    let lock = standby::lock(path).await?;
                    tracing::info!("the other builder has ended: taking work");
                    unit.starting();
                    clear_handover(h.as_ref(), &key).await?;
                    lock
                }
            };
            anyhow::Ok((lock, Lane::new(cfg).await?))
        };
        let ended = async {
            match running.as_mut() {
                // Closing the runner's status channel wakes this wait.
                Some(service) => drop(service.wait(|_| false).await),
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            begun = begin => begun.map(Some),
            () = ended => Ok(None),
            () = follow_waits(clock.as_ref(), &waits) => {
                unreachable!("the waits are followed for ever")
            }
            Some(()) = stops.next() => Ok(None),
        }
    };
    let (_lock, lane) = match begun {
        Ok(Some(begun)) => begun,
        // No build runs yet.
        other => {
            let stopped = match running {
                Some(service) => service.stop().await,
                None => Ok(()),
            };
            other?;
            stopped?;
            return display(json!({"stopped":true}));
        }
    };
    let worker = Worker::new(lane);
    // From here on a start can run builds, so a stop waits for it and for them.
    let obeying = tokio::spawn(obey(worker.clone(), stops));
    let (mut resources, mut owning) = (None, None);
    // A start that fails can have builds that run too, so it ends as any other failure.
    let served: Result<()> = async {
        // First, so that no recovered build starts under the host file's figures alone. To
        // the end of the process, so that a change reaches the steps of a handover too.
        resources = Some(worker.follow_resources(h.clone()).await);
        let requests = serve_requests(&worker, h.as_ref(), &mut running, start);
        tokio::pin!(requests);
        let starting = worker.start(h.clone());
        tokio::pin!(starting);
        let mut requests_ended = None;
        let ownership = loop {
            tokio::select! {
                ownership = &mut starting => break owning.insert(ownership?),
                ended = &mut requests, if requests_ended.is_none() => {
                    // Keep `builder.lock` until outstanding startup work finishes.
                    worker.close();
                    requests_ended = Some(ended);
                }
            }
        };
        if let Some(ended) = requests_ended {
            return ended;
        }
        unit.begin(Builder::new(contracts, worker.clone()));
        if !worker.is_closing() {
            open.send_replace(true);
            worker.admit();
        }
        let mut control = h.doc_watch(&key).await?;
        loop {
            tokio::select! {
                // A stop first: with no service yet, `requests` would start one.
                biased;
                () = worker.closed() => break,
                result = &mut *ownership => { result??; break }
                update = control.next() => {
                    let d = update.context("control stream ended")??;
                    if d.value["state"] == "handover" || d.value["state"] == "retired" {
                        break
                    }
                }
                ended = &mut requests => return ended,
            }
        }
        Ok(())
    }
    .await;
    // Without a finished start this builder has given no sign of life.
    if owning.is_some()
        && let Err(error) = worker.withdraw(h.as_ref()).await
    {
        tracing::warn!(%error, "the last sign of life stays until it is too old");
    }
    let stopped: Result<()> = match running {
        // A request that is answered now can wait for a build.
        Some(running) => match running.stop_unless(worker.ended_running()).await {
            Some(stopped) => stopped.map_err(Into::into),
            None => Ok(()),
        },
        None => Ok(()),
    };
    // Say so now: the exit waits for the running builds.
    if let Some(error) = served.as_ref().err().or(stopped.as_ref().err()) {
        tracing::error!(%error, "the service failed; exiting after the running builds");
    }
    tracing::info!("no request is taken any more: exiting after the running builds");
    worker.quiesce();
    worker.drained().await;
    worker.share_peaks(h.as_ref()).await;
    if let Some(ownership) = owning
        && !ownership.is_finished()
    {
        ownership.abort();
        // Its work must have stopped before another builder gets the lock.
        let _ = ownership.await;
    }
    worker.recovery_ended().await;
    if let Some(resources) = resources {
        resources.abort();
    }
    obeying.abort();
    worker.shutdown_remote().await;
    // Why the request service ended says more than that it did.
    stopped?;
    served?;
    display(json!({"stopped":true}))
}
/// Serve requests until a failure that is not the hub's own. The hub, full or away, ends
/// the kit's service at its first answer. Running builds can take hours, so the service
/// starts again beside them, and the hub gives it the request again (hgl-ai#3940).
async fn serve_requests<F>(
    worker: &Worker,
    h: &dyn Hub,
    running: &mut Option<Running>,
    start: impl Fn() -> F,
) -> Result<()>
where
    F: Future<Output = hgl_ai_kit::hub::Result<Running>>,
{
    loop {
        if let Some(service) = running.as_mut() {
            // Closing the runner's status channel wakes this wait.
            service.wait(|_| false).await;
        }
        let ended = match running.take() {
            Some(service) => service.join().await,
            None => start().await.map(|service| *running = Some(service)),
        };
        match ended {
            Err(error @ HubError::Unreachable { .. }) => {
                tracing::warn!(%error, "the request service ended, and is started again");
                worker.result_pause(h).await;
            }
            Err(error) => return Err(error.into()),
            Ok(()) if running.is_none() => bail!("the request service ended"),
            Ok(()) => tracing::info!("the request service runs again"),
        }
    }
}
// A builder that is down cannot be reached on its own host, so its peers can set its state.
// A handover is for the successor on the same host only.
fn control_host<'a>(cfg: &'a Settings, cmd: &str, args: &'a [String]) -> Result<&'a str> {
    match args {
        [] => Ok(&cfg.host),
        [flag, host] if flag == "--host" && cmd != "handover" => {
            ensure!(
                *host == cfg.host || cfg.peers.contains_key(host),
                "{host} is no builder of this host file"
            );
            Ok(host)
        }
        _ => bail!("unexpected arguments"),
    }
}
/// The waits in force on a builder, as it shows them on the hub.
async fn waits(h: &dyn Hub, here: &str, args: &[String]) -> Result<Done> {
    let host = match args {
        [] => here,
        [flag, host] if flag == "--host" => host,
        _ => bail!("waits [--host HOST]"),
    };
    ensure!(hgl_ai_kit::hub::is_host(host), "invalid host");
    let doc = h.doc_get(&waits_doc(host)).await?;
    let value = doc
        .with_context(|| format!("the builder of {host} has shown no waits"))?
        .value;
    let text = render::waits(host, &value);
    Ok(Done::new(value, text))
}
// These host commands use the same settings and credentials as serve.
async fn control(h: &dyn Hub, host: &str, cmd: &str) -> Result<Done> {
    let state = match cmd {
        "drain" => "draining",
        "resume" => "active",
        "retire" => "retired",
        "handover" => "handover",
        _ => bail!("unknown control"),
    };
    let key = format!("doc.builder.control.{host}");
    let value = json!({"state":state});
    let write = async {
        match h.doc_get(&key).await? {
            Some(d) => {
                crate::service::note_written(h, &d.value, d.revision.0).await?;
                h.doc_update(&key, value.clone(), d.revision).await?
            }
            None => h.doc_create(&key, value.clone()).await?,
        };
        Ok::<_, anyhow::Error>(())
    };
    write.await.with_context(|| {
        let mut why = format!("run {cmd} on a builder's host as the builder service user");
        if matches!(cmd, "retire" | "resume") {
            why.push_str(&format!(
                ", or `hgl-ai build override {cmd} {host} --reason TEXT` as the operator"
            ));
        }
        why
    })?;
    display(value)
}
/// `build override` alone. `skip` and `unskip` are the kit's.
const WAYS: &str = "\
end BUILD [--host HOST]                end it as not run; HOST: a builder that acts for
                                       one that is no longer in the host file
fresh BUILD                            build it again and replace its result
without BUILD STEP                     build a landed artifact again without one step
recipe UNIT [--repo REPO] [--host HOST]  take the unit's recipe from main now
tree-remove PLACE                      save what is not on the forge and remove the place
settle RECORD --host HOST              free the checkouts that a command of a former start
                                       keeps, as nothing proves that it ended. On every
                                       platform first make sure that it is gone: that no
                                       process of it is found is no proof
retire HOST                            its builder will not come back: it takes no build,
                                       and another builder can end what it left
resume HOST                            its builder, drained or retired, may take builds
                                       again; a retired one does from its next start
skip MESSAGE                           set aside a message that the builder cannot get past
unskip MESSAGE                         give it to the builder again
Each takes --reason TEXT [--thread ID] [--id ID]. With --id, end, fresh and without take
     --host HOST or --any-host: where the first request went, if none has taken it yet.";
/// What the operator says of the request of an override, beside its body.
#[derive(Debug, Default, PartialEq)]
struct Asked {
    /// The id of the request that is asked again.
    id: Option<String>,
    /// Where it is to go: to that builder, which acts for the build's own, or to any.
    to: Option<Option<String>>,
}
fn override_body(args: &[String]) -> Result<(Value, Asked)> {
    let [way, id, rest @ ..] = args else {
        bail!("override WAY ITEM --reason REASON\n{WAYS}")
    };
    let mut asked = Asked::default();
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
    let sent = matches!(way.as_str(), "end" | "fresh" | "without");
    loop {
        if let [flag, rest @ ..] = tail
            && flag == "--any-host"
            && sent
        {
            ensure!(asked.to.is_none(), "name one destination");
            asked.to = Some(None);
            tail = rest;
            continue;
        }
        let [flag, value, rest @ ..] = tail else {
            break;
        };
        match flag.as_str() {
            "--host" if way == "recipe" => b["item"]["host"] = value.clone().into(),
            "--repo" if way == "recipe" => b["item"]["repo"] = value.clone().into(),
            "--host" if way == "settle" => b["item"]["host"] = value.clone().into(),
            "--host" if sent => {
                ensure!(hgl_ai_kit::hub::is_host(value), "invalid override host");
                ensure!(asked.to.is_none(), "name one destination");
                asked.to = Some(Some(value.clone()));
            }
            "--reason" => b["reason"] = value.clone().into(),
            "--thread" => b["thread"] = value.clone().into(),
            "--id" => {
                ensure!(hgl_ai_kit::hub::is_id(value), "--id is not a request id");
                asked.id = Some(value.clone());
            }
            "--value" => b["value"] = value.clone().into(),
            _ => bail!("unexpected option {flag}"),
        }
        tail = rest;
    }
    ensure!(
        tail.is_empty() && b["reason"].as_str().is_some_and(|s| !s.trim().is_empty()),
        "override requires --reason"
    );
    ensure!(
        way != "settle" || crate::container::valid_nonce(id) && b["item"]["host"].is_string(),
        "settle RECORD --host HOST: RECORD is the 32 digits that the builder's error names"
    );
    Ok((b, asked))
}
/// Whether the operator retired the builder of `host`. It takes no request any more.
async fn is_retired(h: &dyn Hub, host: &str) -> Result<bool> {
    let control = h.doc_get(&format!("doc.builder.control.{host}")).await?;
    Ok(control.is_some_and(|d| d.value["state"] == "retired"))
}
/// The landed artifact `id` that no builder has taken yet, as `status` and `list` show it.
fn untaken(id: &str, claim: &Value) -> Value {
    let mut row = json!({"id":id,"purpose":"artifact","status":"queued","host":claim["host"],
        "reason":"no builder has taken it yet; a release first waits for its packages"});
    for k in ["repo", "unit", "head", "platform", "arch"] {
        row[k] = claim["asked"]["event"]["body"][k].clone();
    }
    row
}
const LIST: &str = "list [UNIT] [--repo REPO] [--status STATUS] [--platform PLATFORM] \
    [--host HOST] [--purpose PURPOSE] [--limit N]";
/// The builds that `list` is to show.
#[derive(Debug, Default)]
struct Filter {
    unit: Option<String>,
    repo: Option<String>,
    status: Option<BuildStatus>,
    platform: Option<Platform>,
    host: Option<String>,
    purpose: Option<String>,
    limit: Option<usize>,
}
impl Filter {
    fn parse(args: &[String]) -> Result<Self, Usage> {
        fn once<T>(slot: &mut Option<T>, name: &str, value: T) -> Result<(), Usage> {
            match slot.replace(value) {
                None => Ok(()),
                Some(_) => Err(Usage(format!("{name} is given twice; {LIST}"))),
            }
        }
        let mut filter = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if !arg.starts_with('-') {
                once(&mut filter.unit, "UNIT", arg.clone())?;
                continue;
            }
            let flag = arg.as_str();
            if !matches!(
                flag,
                "--repo" | "--status" | "--platform" | "--host" | "--purpose" | "--limit"
            ) {
                return Err(Usage(format!("unknown option {flag}; {LIST}")));
            }
            let value = args
                .next()
                .filter(|v| !v.trim().is_empty() && !v.starts_with("--"))
                .ok_or_else(|| Usage(format!("{flag} needs a value; {LIST}")))?;
            let bad = |want: &str| Usage(format!("{flag} {value}: expected {want}"));
            match flag {
                "--repo" => once(&mut filter.repo, flag, value.clone())?,
                "--status" => {
                    let status = serde_json::from_value::<BuildStatus>(value.as_str().into())
                        .map_err(|_| {
                            bad("queued, paused, running, pass, fail, not-run or stopped")
                        })?;
                    once(&mut filter.status, flag, status)?;
                }
                "--platform" => {
                    let platform = value
                        .parse::<Platform>()
                        .map_err(|_| bad("linux, macos or windows"))?;
                    once(&mut filter.platform, flag, platform)?;
                }
                "--host" => once(&mut filter.host, flag, value.clone())?,
                "--purpose" => {
                    if !matches!(
                        value.as_str(),
                        "iterate" | "ready" | "gate" | "custom" | "release" | "artifact"
                    ) {
                        return Err(bad("iterate, ready, gate, custom, release or artifact"));
                    }
                    once(&mut filter.purpose, flag, value.clone())?;
                }
                _ => {
                    let limit = value.parse::<usize>().ok().filter(|n| *n > 0);
                    let limit = limit.ok_or_else(|| bad("a whole number from 1"))?;
                    once(&mut filter.limit, flag, limit)?;
                }
            }
        }
        Ok(filter)
    }
    fn apply(&self, rows: &mut Vec<Value>) {
        let wanted = [
            ("unit", self.unit.as_deref()),
            ("repo", self.repo.as_deref()),
            ("status", self.status.map(BuildStatus::as_str)),
            ("platform", self.platform.map(Platform::as_str)),
            ("host", self.host.as_deref()),
            ("purpose", self.purpose.as_deref()),
        ];
        rows.retain(|r| {
            wanted
                .iter()
                .all(|(key, want)| want.is_none_or(|want| r[*key] == want))
        });
        if let Some(limit) = self.limit {
            // An ID starts with the time it was made.
            rows.sort_by(|a, b| b["id"].as_str().cmp(&a["id"].as_str()));
            rows.truncate(limit);
        }
    }
}
const SPEED: &str = "speed [UNIT] [--repo REPO] [--unit UNIT] [--platform PLATFORM] [--limit N]";
/// Platform selector for `speed`: an OS alone, or `<os>-<arch>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PlatformFilter {
    platform: Platform,
    arch: Option<&'static str>,
}
impl PlatformFilter {
    fn parse(value: &str) -> Option<Self> {
        let (os, arch) = match value.split_once('-') {
            Some((os, arch)) => (os, Some(arch)),
            None => (value, None),
        };
        let platform = os.parse::<Platform>().ok()?;
        let arch = match arch {
            None => None,
            Some("x86_64") => Some("x86_64"),
            Some("aarch64" | "arm64") => Some("aarch64"),
            Some(_) => return None,
        };
        Some(Self { platform, arch })
    }
    fn matches(self, row: &Value) -> bool {
        row["platform"] == self.platform.as_str()
            && self.arch.is_none_or(|arch| row["arch"] == arch)
    }
}
/// The builds that `speed` summarizes.
#[derive(Debug, Default)]
struct SpeedFilter {
    unit: Option<String>,
    repo: Option<String>,
    platform: Option<PlatformFilter>,
    limit: Option<usize>,
}
impl SpeedFilter {
    fn parse(args: &[String]) -> Result<Self, Usage> {
        fn once<T>(slot: &mut Option<T>, name: &str, value: T) -> Result<(), Usage> {
            match slot.replace(value) {
                None => Ok(()),
                Some(_) => Err(Usage(format!("{name} is given twice; {SPEED}"))),
            }
        }
        let mut filter = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            if !arg.starts_with('-') {
                if arg.is_empty() {
                    return Err(Usage(format!("UNIT needs a value; {SPEED}")));
                }
                if !unit_ok(arg) {
                    return Err(Usage(format!("UNIT {arg}: expected a unit name")));
                }
                once(&mut filter.unit, "UNIT", arg.clone())?;
                continue;
            }
            let (flag, inline) = match arg.split_once('=') {
                Some((flag, value)) => (flag, Some(value)),
                None => (arg.as_str(), None),
            };
            if !matches!(flag, "--repo" | "--unit" | "--platform" | "--limit") {
                return Err(Usage(format!("unknown option {flag}; {SPEED}")));
            }
            let reject = if flag == "--limit" { "--" } else { "-" };
            let value = match inline {
                Some(value) => (!value.is_empty()).then_some(value),
                None => args
                    .next()
                    .map(String::as_str)
                    .filter(|v| !v.is_empty() && !v.starts_with(reject)),
            }
            .ok_or_else(|| Usage(format!("{flag} needs a value; {SPEED}")))?;
            let bad = |want: &str| Usage(format!("{flag} {value}: expected {want}"));
            match flag {
                "--repo" => {
                    if check_repo(value).is_err() {
                        return Err(bad("a repository name"));
                    }
                    once(&mut filter.repo, flag, value.to_owned())?;
                }
                "--unit" => {
                    if !unit_ok(value) {
                        return Err(bad("a unit name"));
                    }
                    once(&mut filter.unit, flag, value.to_owned())?;
                }
                "--platform" => {
                    let platform = PlatformFilter::parse(value)
                        .ok_or_else(|| bad("linux, macos, windows or <os>-<arch>"))?;
                    once(&mut filter.platform, flag, platform)?;
                }
                _ => {
                    let limit = value.parse::<usize>().ok().filter(|n| *n > 0);
                    let limit = limit.ok_or_else(|| bad("a whole number from 1"))?;
                    once(&mut filter.limit, flag, limit)?;
                }
            }
        }
        Ok(filter)
    }
    fn apply(&self, rows: &mut Vec<Value>) {
        rows.retain(|r| {
            r["status"] == "pass"
                && r["reused"].is_null()
                && r["replaced"].is_null()
                && r["without"].is_null()
                && self.unit.as_deref().is_none_or(|unit| r["unit"] == unit)
                && self.repo.as_deref().is_none_or(|repo| r["repo"] == repo)
                && self.platform.is_none_or(|platform| platform.matches(r))
        });
        if let Some(limit) = self.limit {
            // An ID starts with the time it was made.
            rows.sort_by(|a, b| b["id"].as_str().cmp(&a["id"].as_str()));
            rows.truncate(limit);
        }
    }
}
/// Whether the result in `row` counts no more: its work, maybe another build's, is replaced.
async fn is_replaced(h: &dyn Hub, row: &Value) -> Result<bool> {
    if row["replaced"].is_object() {
        return Ok(true);
    }
    let Some(work) = row["reused"]["from"].as_str() else {
        return Ok(false);
    };
    let work = h.doc_get(&format!("doc.builder.build.{work}")).await?;
    Ok(work.is_some_and(|d| d.value["replaced"].is_object()))
}
/// Whether this command runs in a turn. The relay there gives the builds alone, of what the
/// builder keeps on the hub, and gives each request an ID of its own.
fn in_turn(h: &dyn Hub) -> bool {
    h.identity() == hgl_ai_kit::hub::relay::IDENTITY
}
/// The command that gets past the state of the build `row`, whose builder has the state
/// `control`, and the one to use instead if that builder is gone, where that is not known.
async fn way_out(
    h: &dyn Hub,
    row: &Value,
    control: Option<&str>,
) -> Result<Option<(String, Option<String>)>> {
    let (Some(id), Some(status)) = (row["id"].as_str(), row["status"].as_str()) else {
        return Ok(None);
    };
    let over = "hgl-ai build override";
    let way = match status {
        "queued" | "running" => {
            let end = format!("{over} end {id} --reason TEXT");
            let host = row["host"].as_str().unwrap_or_default();
            // A builder that gives no sign of life would not get the request.
            let other = match in_turn(h) {
                true => None,
                false => stand_in(h, host).await?,
            };
            let on = |host: &str| format!("{end} --host {host}");
            if status == "queued" && matches!(control, Some("draining" | "retired")) {
                let resume = format!("{over} resume {host} --reason TEXT");
                return Ok(Some((resume, other.map(|other| on(&other.host)))));
            }
            return Ok(Some(match other {
                None => (end, None),
                Some(other) if other.gone => (on(&other.host), None),
                Some(other) => {
                    let on = on(&other.host);
                    (end, Some(on))
                }
            }));
        }
        // The same ask is at fault again.
        "not-run" if row["not_run_cause"] == "invalid-request" => return Ok(None),
        "not-run" => {
            let again = format!("hgl-ai build again {id}");
            // Its checkout was not free, and the reason names the command for that.
            let mut parts = row["reason"].as_str().unwrap_or_default().split('`');
            match parts.find(|part| part.starts_with(crate::exec::launch::SETTLE)) {
                Some(settle) => {
                    format!(
                        "make sure that the former command is gone, then {settle}, then {again}"
                    )
                }
                None => again,
            }
        }
        "pass" | "fail" => match is_replaced(h, row).await? {
            true => format!("hgl-ai build again {id}"),
            false => format!("{over} fresh {id} --reason TEXT"),
        },
        _ => return Ok(None),
    };
    Ok(Some((way, None)))
}
/// The ID of a new override to `host`. It says where the request goes, as nothing else does
/// before a builder takes it: one asked again must go there too.
fn override_id(host: Option<&str>) -> String {
    let id = hgl_ai_kit::hub::new_id();
    match host {
        Some(host) => format!("{id}-on-{host}"),
        None => format!("{id}-any"),
    }
}
/// The host that `id` of [`override_id`] says, `Some(None)` for any. `None`: it is no such ID.
fn id_host(id: &str) -> Option<Option<&str>> {
    let (own, to) = id.split_at_checked(32)?;
    if !own.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match to {
        "-any" => Some(None),
        _ => {
            let host = to.strip_prefix("-on-")?;
            hgl_ai_kit::hub::is_host(host).then_some(Some(host))
        }
    }
}
/// The host that the override `id` named when it was first asked, once a builder has taken
/// it: the kit's claim has its envelope. The outer `None`: none has.
async fn first_host(h: &dyn Hub, id: &str) -> Result<Option<Option<String>>> {
    let claim = h
        .doc_get(&format!("doc.builder.override-claim.{id}"))
        .await?;
    Ok(claim.map(|d| d.value["env"]["host"].as_str().map(str::to_owned)))
}
async fn override_host(h: &dyn Hub, body: &Value) -> Result<Option<String>> {
    let item = &body["item"];
    let id = item["id"].as_str().context("missing override item")?;
    let host = match body["way"].as_str() {
        Some("tree-remove") => id
            .split_once('=')
            .context("expected place key")?
            .0
            .to_owned(),
        Some(way @ ("end" | "fresh" | "without")) => {
            let build = format!("doc.builder.build.{id}");
            let host = if way == "end"
                && h.doc_get(&build).await?.is_none()
                && let Some(claim) = h.doc_get(&claim_doc(id)).await?
            {
                // Any builder can settle a claim that none has taken.
                if claim.value["submission"].is_null() {
                    return Ok(None);
                }
                let host = claim.value["host"].as_str();
                host.context("missing claim host")?.to_owned()
            } else {
                saved_host(h, id, way != "end").await?
            };
            // Another builder answers for one that does not come back.
            if is_retired(h, &host).await? {
                return Ok(None);
            }
            host
        }
        Some("recipe" | "settle") if item["host"].is_string() => {
            item["host"].as_str().unwrap().to_owned()
        }
        _ => return Ok(None),
    };
    ensure!(
        hgl_ai_kit::hub::is_host(&host) && (item["host"].is_null() || item["host"] == host),
        "invalid override host"
    );
    Ok(Some(host))
}
async fn client(h: &dyn Hub, cmd: &str, args: &[String], request: Option<Value>) -> Result<Done> {
    let mut asked = Asked::default();
    let (cmd, request) = if cmd == "recipe" {
        const USAGE: &str = "recipe activate UNIT [--repo REPO] [--host HOST]";
        let [activate, unit, rest @ ..] = args else {
            bail!(USAGE)
        };
        ensure!(activate == "activate", USAGE);
        let mut body = json!({"way":"recipe","item":{"id":unit},
            "reason":"operator requested activation of the landed recipe"});
        for option in rest.chunks(2) {
            match option {
                [flag, repo] if flag == "--repo" => body["item"]["repo"] = repo.clone().into(),
                [flag, host] if flag == "--host" => body["item"]["host"] = host.clone().into(),
                _ => bail!(USAGE),
            }
        }
        ("override", Some(body))
    } else if cmd == "override" && !args.is_empty() {
        let (body, of) = override_body(args)?;
        asked = of;
        ("override", Some(body))
    } else if cmd == "override" && request.is_none() {
        let names = WAYS.lines().filter_map(|l| l.split(' ').next());
        let ways: Vec<_> = names.filter(|w| !matches!(*w, "" | "Each")).collect();
        return Ok(Done::new(json!(ways), WAYS));
    } else {
        (cmd, request)
    };
    match cmd {
        "list" => {
            let filter = Filter::parse(args)?;
            let mut rows = records(h).await?;
            let known: BTreeSet<_> = rows
                .iter()
                .filter_map(|r| r["id"].as_str().map(str::to_owned))
                .collect();
            for name in h.doc_keys(CLAIMS).await? {
                if let Some(id) = name.strip_prefix(CLAIMS)
                    && !known.contains(id)
                    && let Some(claim) = h.doc_get(&name).await?
                {
                    rows.push(untaken(id, &claim.value));
                }
            }
            filter.apply(&mut rows);
            // `status` has the texts of an artifact's files.
            for row in rows.iter_mut().filter_map(Value::as_object_mut) {
                row.remove("files");
            }
            let text = crate::render::list(&rows);
            Ok(Done::new(rows.into(), text))
        }
        "speed" => {
            let filter = SpeedFilter::parse(args)?;
            let mut rows = records(h).await?;
            filter.apply(&mut rows);
            let mut groups: BTreeMap<String, Vec<Summary>> = BTreeMap::new();
            for r in &rows {
                let key = format!(
                    "{}/{}/{}-{}",
                    r["repo"], r["unit"], r["platform"], r["arch"]
                );
                groups
                    .entry(key.replace('"', ""))
                    .or_default()
                    .push(serde_json::from_value(r.clone())?);
            }
            let report: BTreeMap<&str, Stats> = groups
                .iter()
                .map(|(k, rows)| (k.as_str(), summarize(&rows.iter().collect::<Vec<_>>())))
                .collect();
            let table_rows: Vec<_> = report
                .iter()
                .map(|(&group, stats)| SpeedRow {
                    group: group.to_owned(),
                    count: stats.count,
                    median_ms: stats.median_ms,
                    p90_ms: stats.p90_ms,
                    max_ms: stats.max_ms,
                    hosts: stats.hosts.clone(),
                })
                .collect();
            let value = serde_json::to_value(&report)?;
            Ok(Done::new(value, render::speed(&table_rows)))
        }
        // The step figures in force, by host: each builder writes its own.
        "resources" => {
            let mut names = match args {
                [] => h.doc_keys(IN_FORCE).await?,
                [host] if hgl_ai_kit::hub::is_host(host) => vec![format!("{IN_FORCE}{host}")],
                _ => return Err(Usage("builder resources [HOST]".into()).into()),
            };
            names.sort();
            let mut rows = Vec::new();
            for name in names {
                let doc = h.doc_get(&name).await?;
                rows.push(doc.with_context(|| format!("no {name}"))?.value);
            }
            let text = render::resources(&rows);
            Ok(Done::new(rows.into(), text))
        }
        "status" => {
            let id = args.first().context("status BUILD")?;
            check_build_id(id)?;
            let mut control = None;
            let mut row = match h.doc_get(&format!("doc.builder.build.{id}")).await? {
                Some(d) => {
                    // Only a queued build's way out depends on it, and a turn's relay
                    // refuses it: the row's reason names a drain there.
                    if d.value["status"] == "queued"
                        && !in_turn(h)
                        && let Some(host) = d.value["host"].as_str()
                    {
                        control = h.doc_get(&format!("doc.builder.control.{host}")).await?;
                    }
                    d.value
                }
                None => {
                    let claim = h.doc_get(&claim_doc(id)).await?.context("unknown build")?;
                    untaken(id, &claim.value)
                }
            };
            let state = control.as_ref().and_then(|d| d.value["state"].as_str());
            if let Some((way, if_gone)) = way_out(h, &row, state).await? {
                row["way_out"] = way.into();
                if let Some(way) = if_gone {
                    row["way_out_if_builder_gone"] = way.into();
                }
            }
            let text = render::status(&row);
            Ok(Done::new(row, text))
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
            let version = match cmd {
                "override" => 3,
                "run" | "again" => 2,
                _ => 1,
            };
            let way = b["way"].as_str().unwrap_or_default().to_owned();
            let mut draft = Draft::new(format!("req.builder.{cmd}"), b).v(version);
            let mut to = None;
            if cmd == "override" {
                // Asked again, it goes where it went first, or it is another request.
                let first = match &asked.id {
                    Some(id) if !in_turn(h) => first_host(h, id).await?,
                    _ => None,
                };
                to = match (asked.to, first) {
                    (Some(to), Some(first)) => {
                        ensure!(
                            to == first,
                            "that request went to {}: ask again without a destination, or \
                             ask anew",
                            first.as_deref().unwrap_or("any builder")
                        );
                        first
                    }
                    (Some(to), None) | (None, Some(to)) => to,
                    (None, None) => match asked.id.as_deref().and_then(id_host) {
                        Some(host) => host.map(str::to_owned),
                        None => override_host(h, &draft.body).await?,
                    },
                };
                let id = asked.id.unwrap_or_else(|| override_id(to.as_deref()));
                draft = draft.id(id);
                if let Some(host) = &to {
                    draft = draft.host(host.clone());
                }
            }
            let reply = match h
                .request(draft, h.clock().now() + chrono::Duration::minutes(5))
                .await?
            {
                Answer::Reply(m) => Reply::of(&m.body).context("invalid reply")?.1,
                Answer::NoAnswer { id } => {
                    // In a turn it is not the ID of the draft.
                    let sent = matches!(&*way, "end" | "fresh" | "without");
                    let same = match &to {
                        _ if !sent || id_host(&id) == Some(to.as_deref()) => String::new(),
                        Some(host) => format!(" --host {host}"),
                        None => " --any-host".into(),
                    };
                    bail!(unanswered(cmd, &way, &id, &same))
                }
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
/// What to do after the request `id` had no answer. `same`: what the operator must say to
/// ask for the same again, beside the ID.
fn unanswered(cmd: &str, way: &str, id: &str, same: &str) -> String {
    let mut why = format!("outcome unknown for {id}");
    if cmd != "override" {
        return why;
    }
    why.push_str(&format!(": ask again with --id {id}{same}. "));
    why.push_str(&match way {
        // Any builder does these.
        "retire" | "resume" => format!(
            "With no builder up, run `hgl-ai builder {way}` on that host as the builder \
             service user"
        ),
        // No other builder has the record.
        "settle" => "Only the builder of that host can settle its record: if it is down, \
                     start it first"
            .into(),
        _ => "If that builder will not come back, `hgl-ai build override retire HOST \
              --reason TEXT`, and ask anew"
            .into(),
    });
    why
}
#[derive(Debug, Default, Serialize)]
struct Stats {
    count: usize,
    median_ms: Option<f64>,
    p90_ms: Option<u64>,
    #[serde(skip)]
    max_ms: Option<u64>,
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
        max_ms: times.last().copied(),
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
    use hgl_ai_kit::testing::relay::PlayedRelay;
    use std::ffi::OsString;

    /// hgl-ai#3219: `systemctl stop` sends it, and it must not end the builder at once.
    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn a_term_is_an_orderly_stop() {
        for number in [libc::SIGTERM, libc::SIGINT] {
            let mut stops = stops().unwrap();
            // SAFETY: raise has no memory-safety preconditions, and the signal is caught.
            assert_eq!(unsafe { libc::raise(number) }, 0);
            // It came before the wait, as during a start.
            assert_eq!(stops.next().await, Some(()));
        }
    }

    /// The command with `env`, and with a host file that is not there.
    async fn command(env: BTreeMap<OsString, OsString>, args: &[&str]) -> Result<Done> {
        let args = ["build"].iter().chain(args).map(|a| a.to_string());
        let ctx = Ctx {
            host_file: Some("no-such-host-file.toml".into()),
            args: args.collect(),
            env,
            ..Ctx::default()
        };
        tokio::task::spawn_blocking(move || Build.run(&ctx))
            .await
            .unwrap()
    }

    /// A hub with the builder's rights, and the relay of a controller's turn on it. The
    /// relay would send an override, so that a refusal of one is the command's.
    async fn turn() -> (
        hgl_ai_kit::hub::memory::MemoryHub,
        hgl_ai_kit::clock::ScriptedClock,
        PlayedRelay,
    ) {
        let (hub, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(false));
        hub.unit("bridge", "bridge", true);
        let sends = [
            ("req.builder.again", 2),
            ("req.builder.log", 1),
            ("req.builder.override", 2),
        ];
        let bridge = Arc::new(hub.connect("bridge.host-a"));
        let relay = PlayedRelay::serve(bridge, "desk", "controller", &sends)
            .await
            .unwrap();
        (hub, clock, relay)
    }

    const BUILT: &str = "20261218-160000-7a6b5c";

    /// hgl-ai#3674
    #[tokio::test]
    async fn a_command_in_a_turn_gives_the_output_of_the_hub() {
        use futures::StreamExt;
        let (hub, _, relay) = turn().await;
        let builder = hub.connect("builder");
        let op = hub.connect("operator");
        let row = json!({"v":1,"id":BUILT,"repo":"demo","unit":"demo","purpose":"ready",
            "host":"host-a","platform":"linux","arch":"x86_64","executor":"local",
            "status":"pass","started_at":"20261218T160000Z","log_dir":"","steps":[]});
        let name = format!("doc.builder.build.{BUILT}");
        builder.doc_create(&name, row).await.unwrap();
        let claim = json!({"host":"host-a","asked":{"event":{"body":{"unit":"release"}}}});
        let untaken = claim_doc("20261218-160000-7a6b5d");
        builder.doc_create(&untaken, claim).await.unwrap();
        for args in [
            &["status", BUILT][..],
            &["list"],
            &["list", "demo"],
            &["speed"],
        ] {
            let rest: Vec<_> = args[1..].iter().map(|a| a.to_string()).collect();
            let on_hub = client(&op, args[0], &rest, None).await.unwrap();
            assert_eq!(command(relay.env(), args).await.unwrap(), on_hub);
        }

        let mut requests = builder.requests("builder").await.unwrap();
        let mut answer = async |value: Value| {
            let d = requests.next().await.unwrap().unwrap();
            let m = d.message.clone().unwrap();
            let body = json!({"id":m.env.id,"state":"done","value":value});
            builder.answer(&m, body).await.unwrap();
            d.ack().await.unwrap();
            m
        };
        let log = json!({"data":STANDARD.encode("a line of the log\n")});
        for (args, value, text) in [
            (
                &["log", BUILT, "--step", "check"][..],
                log,
                "a line of the log\n",
            ),
            (
                &["again", BUILT][..],
                json!({"id":"20261218-160000-7a6b5e"}),
                "20261218-160000-7a6b5e",
            ),
        ] {
            let rest: Vec<_> = args[1..].iter().map(|a| a.to_string()).collect();
            let asked = client(&op, args[0], &rest, None);
            let (on_hub, first) = tokio::join!(asked, answer(value.clone()));
            let (in_turn, second) = tokio::join!(command(relay.env(), args), answer(value));
            let on_hub = on_hub.unwrap();
            assert_eq!(on_hub.text, text);
            assert_eq!(in_turn.unwrap(), on_hub);
            assert_eq!(second.body, first.body);
            assert_eq!(second.env.v, first.env.v);
            assert_eq!(second.env.seat.as_deref(), Some("desk"));
        }
    }

    /// hgl-ai#5379, hgl-ai#5506
    #[tokio::test]
    async fn list_shows_the_builds_that_every_filter_wants() {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(false));
        let builder = hub.connect("builder");
        let op = hub.connect("operator");
        let id = |n: usize| format!("20261218-16000{n}-7a6b5c");
        // Not in the order of their times.
        for (n, repo, unit, platform, status, host, purpose) in [
            (3, "demo", "kit", "linux", "fail", "host-a", "gate"),
            (0, "demo", "kit", "linux", "pass", "host-b", "iterate"),
            (2, "other", "kit", "macos", "not-run", "host-a", "ready"),
            (1, "demo", "app", "macos", "fail", "host-b", "gate"),
        ] {
            let row = json!({"id":id(n),"repo":repo,"unit":unit,"platform":platform,
                "status":status,"host":host,"purpose":purpose,
                "started_at":format!("20261218T16000{n}Z"),"files":{"unit.toml":""}});
            let name = format!("doc.builder.build.{}", id(n));
            builder.doc_create(&name, row).await.unwrap();
        }
        // No builder has taken 4 and 5. The claim of 3 has its build.
        for (n, repo, platform, host) in [
            (4, "demo", "linux", "host-a"),
            (5, "other", "macos", "host-b"),
            (3, "demo", "linux", "host-a"),
        ] {
            let claim = json!({"host":host,"asked":{"event":{"body":{
                "repo":repo,"unit":"release","platform":platform}}}});
            builder.doc_create(&claim_doc(&id(n)), claim).await.unwrap();
        }
        let list = async |line: &str| {
            let args: Vec<_> = line.split_whitespace().map(str::to_owned).collect();
            let rows = client(&op, "list", &args, None).await.unwrap().value;
            let rows = rows.as_array().unwrap().clone();
            assert!(rows.iter().all(|r| r["files"].is_null()), "{line}");
            let ids = rows.iter().map(|r| r["id"].as_str().unwrap().to_owned());
            ids.collect::<Vec<_>>()
        };
        for (line, want) in [
            ("", &[0, 1, 2, 3, 4, 5][..]),
            ("kit", &[0, 2, 3]),
            ("--repo demo", &[0, 1, 3, 4]),
            ("--status fail", &[1, 3]),
            ("--status not-run", &[2]),
            ("--status queued", &[4, 5]),
            ("--platform macos", &[1, 2, 5]),
            ("--platform windows", &[]),
            ("--host host-a", &[2, 3, 4]),
            ("--host host-b", &[0, 1, 5]),
            ("--host host-c", &[]),
            ("--purpose gate", &[1, 3]),
            ("--purpose iterate", &[0]),
            ("--purpose ready", &[2]),
            ("--purpose artifact", &[4, 5]),
            ("--purpose custom", &[]),
            ("--repo demo --status queued", &[4]),
            ("release --platform macos", &[5]),
            ("--host host-a --purpose gate", &[3]),
            ("--host host-b --purpose artifact", &[5]),
            ("--repo demo --status fail --platform linux kit", &[3]),
        ] {
            // Without `--limit` the order is the hub's.
            let mut shown = list(line).await;
            shown.sort();
            let want: Vec<_> = want.iter().map(|n| id(*n)).collect();
            assert_eq!(shown, want, "{line}");
        }
        for (line, want) in [
            ("--limit 1", &[5][..]),
            ("--limit 3", &[5, 4, 3]),
            ("--limit 99", &[5, 4, 3, 2, 1, 0]),
            ("kit --limit 2", &[3, 2]),
            ("--host host-a --limit 2", &[4, 3]),
            ("--purpose gate --limit 1", &[3]),
            ("--limit 2 --repo demo --platform linux", &[4, 3]),
        ] {
            let want: Vec<_> = want.iter().map(|n| id(*n)).collect();
            assert_eq!(list(line).await, want, "{line}");
        }
    }

    /// hgl-ai#5506
    #[tokio::test]
    async fn list_renders_a_table_without_json_and_preserves_json_array() {
        let (hub, _, relay) = turn().await;
        let builder = hub.connect("builder");
        let run = async |args: &[&str]| {
            let raw: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let env = relay.env();
            tokio::task::spawn_blocking(move || {
                let mut stdin: &[u8] = &[];
                let mut ctx = hgl_ai_kit::command::parse(&raw, &mut stdin).unwrap();
                ctx.host_file = Some("no-such-host-file.toml".into());
                ctx.env = env;
                let mut out = Vec::new();
                let mut err = Vec::new();
                let code = hgl_ai_kit::command::run_parsed(
                    &Build,
                    &raw,
                    Ok(ctx),
                    &mut stdin,
                    &mut out,
                    &mut err,
                );
                let out = String::from_utf8(out).unwrap();
                let err = String::from_utf8(err).unwrap();
                (code, out, err)
            })
            .await
            .unwrap()
        };
        let (code, out, err) = run(&["build", "list"]).await;
        assert_eq!((code, err.as_str()), (0, ""));
        assert_eq!(out.trim(), "no matching builds");
        let (code, out, err) = run(&["build", "list", "--json"]).await;
        assert_eq!((code, err.as_str()), (0, ""));
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), json!([]));

        let first = "20261218-160000-7a6b5c";
        let second = "20261218-160001-7a6b5d";
        let third = "20261218-160002-7a6b5e";
        builder
            .doc_create(
                &format!("doc.builder.build.{first}"),
                json!({"v":1,"id":first,"repo":"demo","unit":"builder","purpose":"ready",
                    "host":"host-a","platform":"linux","arch":"x86_64","executor":"local",
                    "status":"pass","started_at":"20261218T160000Z","log_dir":"","steps":[],
                    "files":{"unit.toml":""}}),
            )
            .await
            .unwrap();
        builder
            .doc_create(
                &format!("doc.builder.build.{second}"),
                json!({"v":1,"id":second,"repo":"hgl-ai","unit":"kit","purpose":"gate",
                    "host":"host-b","platform":"macos","arch":"aarch64","executor":"local",
                    "status":"fail","started_at":"20261218T160001Z","log_dir":"","steps":[]}),
            )
            .await
            .unwrap();
        builder
            .doc_create(
                &claim_doc(third),
                json!({"host":"host-a","asked":{"event":{"body":{
                    "repo":"demo","unit":"release","platform":"linux"}}}}),
            )
            .await
            .unwrap();

        let (code, out, err) = run(&["build", "list", "--limit", "3"]).await;
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(!out.trim_start().starts_with('['), "{out}");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 4, "{out}");
        let host_col = lines[0].find("HOST").unwrap();
        let purpose_col = lines[0].find("PURPOSE").unwrap();
        let started_col = lines[0].find("STARTED").unwrap();
        assert!(lines[1].starts_with(third), "{out}");
        assert_eq!(&lines[1][started_col..], "-", "{out}");
        assert!(lines[2].starts_with(second), "{out}");
        assert_eq!(lines[2].find("host-b"), Some(host_col), "{out}");
        assert_eq!(lines[2].find("gate"), Some(purpose_col), "{out}");
        assert!(lines[3].starts_with(first), "{out}");
        assert_eq!(lines[3].find("ready"), Some(purpose_col), "{out}");
        assert_eq!(
            lines[3].find("20261218T160000Z"),
            Some(started_col),
            "{out}"
        );

        let (code, out, err) = run(&["build", "list", "--limit", "3", "--json"]).await;
        assert_eq!((code, err.as_str()), (0, ""));
        let parsed: Value = serde_json::from_str(&out).unwrap();
        let rows = parsed.as_array().unwrap();
        let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap()).collect();
        assert_eq!(ids, [third, second, first]);
        assert!(rows.iter().all(|r| r["files"].is_null()));

        let (code, out, err) = run(&["build", "list", "--host", "host-z"]).await;
        assert_eq!((code, err.as_str()), (0, ""));
        assert_eq!(out.trim(), "no matching builds");
        let (code, out, err) = run(&["build", "list", "--host", "host-z", "--json"]).await;
        assert_eq!((code, err.as_str()), (0, ""));
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), json!([]));
    }

    /// hgl-ai#5379, hgl-ai#5506
    #[tokio::test]
    async fn list_refuses_a_bad_filter_as_usage() {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(false));
        let op = hub.connect("operator");
        for (args, want) in [
            (&["--limit", "0"][..], "--limit 0: expected"),
            (&["--limit", "-1"], "--limit -1: expected"),
            (&["--limit", "ten"], "--limit ten: expected"),
            (&["--limit"], "--limit needs a value"),
            (&["--repo", "--status", "fail"], "--repo needs a value"),
            (&["--repo", ""], "--repo needs a value"),
            (&["--host"], "--host needs a value"),
            (&["--host", ""], "--host needs a value"),
            (&["--host", "   "], "--host needs a value"),
            (&["--host", "--status", "fail"], "--host needs a value"),
            (&["--host", "a", "--host", "b"], "--host is given twice"),
            (&["--purpose"], "--purpose needs a value"),
            (&["--purpose", ""], "--purpose needs a value"),
            (&["--purpose", "   "], "--purpose needs a value"),
            (&["--purpose", "--host", "a"], "--purpose needs a value"),
            (&["--purpose", "bogus"], "--purpose bogus: expected"),
            (
                &["--purpose", "gate", "--purpose", "ready"],
                "--purpose is given twice",
            ),
            (&["--status", "not_run"], "--status not_run: expected"),
            (&["--platform", "amiga"], "--platform amiga: expected"),
            (&["--repo", "a", "--repo", "a"], "--repo is given twice"),
            (
                &["--status", "fail", "--status", "pass"],
                "--status is given twice",
            ),
            (
                &["--platform", "linux", "--platform", "macos"],
                "--platform is given twice",
            ),
            (&["--limit", "1", "--limit", "2"], "--limit is given twice"),
            (&["kit", "app"], "UNIT is given twice"),
            (&["--flaky"], "unknown option --flaky"),
            (&["-n", "3"], "unknown option -n"),
        ] {
            let owned: Vec<_> = args.iter().map(|a| a.to_string()).collect();
            let why = client(&op, "list", &owned, None).await.unwrap_err();
            assert!(why.is::<Usage>(), "{args:?}: {why:#}");
            assert!(why.to_string().starts_with(want), "{args:?}: {why:#}");
            let mut full = vec!["list"];
            full.extend_from_slice(args);
            let why = command(BTreeMap::new(), &full).await.unwrap_err();
            assert!(why.is::<Usage>(), "{args:?}: {why:#}");
            assert!(why.to_string().starts_with(want), "{args:?}: {why:#}");
        }
    }

    /// hgl-ai#5451
    #[tokio::test]
    async fn speed_filters_by_repo_unit_platform_and_limit_and_renders_table() {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(false));
        let builder = hub.connect("builder");
        let op = hub.connect("operator");
        let id = |n: usize| format!("20261218-16000{n}-7a6b5c");
        let make = |row: (usize, &str, &str, &str, &str, &str, u64)| {
            let (n, repo, unit, host, platform, arch, wall_ms) = row;
            json!({
                "v": 1, "id": id(n), "repo": repo, "unit": unit, "purpose": "ready",
                "host": host, "platform": platform, "arch": arch, "executor": "local",
                "status": "pass", "started_at": "20261218T160000Z", "wall_ms": wall_ms,
                "log_dir": "", "steps": []
            })
        };
        for spec in [
            (0, "demo", "kit", "host-a", "linux", "x86_64", 1000),
            (2, "demo", "kit", "host-b", "linux", "x86_64", 3000),
            (5, "demo", "kit", "host-a", "linux", "x86_64", 10_000),
            (1, "demo", "app", "host-c", "macos", "aarch64", 5000),
            (4, "other", "kit", "host-c", "macos", "aarch64", 20_000),
        ] {
            let name = format!("doc.builder.build.{}", id(spec.0));
            builder.doc_create(&name, make(spec)).await.unwrap();
        }
        // Excluded builds: failed, reused, replaced, and without.
        let reused = json!({"from": id(0), "host": "host-a", "how": "pass"});
        for (n, extra_key, extra_val) in [
            (6, "status", json!("fail")),
            (7, "reused", reused),
            (8, "replaced", json!({"by": id(5)})),
            (9, "without", json!("lint")),
        ] {
            let mut row = make((n, "demo", "kit", "host-a", "linux", "x86_64", 99_000));
            row[extra_key] = extra_val;
            let name = format!("doc.builder.build.{}", id(n));
            builder.doc_create(&name, row).await.unwrap();
        }
        let speed = async |line: &str| {
            let args: Vec<_> = line.split_whitespace().map(str::to_owned).collect();
            client(&op, "speed", &args, None).await.unwrap()
        };

        let all = speed("").await;
        assert_eq!(
            all.value,
            json!({
                "demo/app/macos-aarch64": {
                    "count": 1, "median_ms": 5000.0, "p90_ms": 5000, "hosts": ["host-c"]
                },
                "demo/kit/linux-x86_64": {
                    "count": 3, "median_ms": 3000.0, "p90_ms": 10_000, "hosts": ["host-a", "host-b"]
                },
                "other/kit/macos-aarch64": {
                    "count": 1, "median_ms": 20_000.0, "p90_ms": 20_000, "hosts": ["host-c"]
                }
            })
        );
        assert!(all.text.starts_with("GROUP"));
        assert!(all.text.contains("MAX"));
        assert!(all.text.contains("demo/kit/linux-x86_64"));
        assert!(all.text.contains("host-a, host-b"));

        // Backward-compatible positional UNIT, --unit, and --unit=.
        let positional = speed("kit").await;
        assert_eq!(positional, speed("--unit kit").await);
        assert_eq!(positional, speed("--unit=kit").await);
        assert_eq!(positional.value.as_object().unwrap().len(), 2);
        assert!(positional.value.get("demo/kit/linux-x86_64").is_some());
        assert!(positional.value.get("other/kit/macos-aarch64").is_some());

        let by_repo = speed("--repo demo").await;
        assert_eq!(by_repo.value.as_object().unwrap().len(), 2);
        assert!(by_repo.value.get("demo/app/macos-aarch64").is_some());
        assert!(by_repo.value.get("demo/kit/linux-x86_64").is_some());

        let by_os = speed("--platform macos").await;
        assert_eq!(by_os, speed("--platform macos-arm64").await);
        assert_eq!(by_os, speed("--platform macos-aarch64").await);
        assert_eq!(by_os.value.as_object().unwrap().len(), 2);

        let by_arch = speed("--platform linux-x86_64").await;
        assert_eq!(by_arch.value.as_object().unwrap().len(), 1);
        assert!(by_arch.value.get("demo/kit/linux-x86_64").is_some());

        // --limit takes the N newest matching passed builds by ID.
        let limited = speed("--repo demo --unit kit --platform linux --limit 2").await;
        assert_eq!(
            limited.value,
            json!({
                "demo/kit/linux-x86_64": {
                    "count": 2, "median_ms": 6500.0, "p90_ms": 10_000, "hosts": ["host-a", "host-b"]
                }
            })
        );
        assert!(limited.text.contains("6.5s"));
        assert!(limited.text.contains("10s"));

        let newest = speed("--limit 1").await;
        assert_eq!(
            newest.value,
            json!({
                "demo/kit/linux-x86_64": {
                    "count": 1, "median_ms": 10_000.0, "p90_ms": 10_000, "hosts": ["host-a"]
                }
            })
        );

        let empty = speed("--platform windows").await;
        assert_eq!(empty.value, json!({}));
        assert_eq!(empty.text, "no matching passed builds\n");

        // Inline `--repo=-demo` is a valid repository name (leading hyphen allowed by schema).
        let dash = SpeedFilter::parse(&["--repo=-demo".into()]).unwrap();
        assert_eq!(dash.repo.as_deref(), Some("-demo"));
        assert_eq!(speed("--repo=-demo").await.value, json!({}));
    }

    /// hgl-ai#5451
    #[tokio::test]
    async fn speed_refuses_a_bad_filter_as_usage() {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(false));
        let op = hub.connect("operator");
        for (args, want) in [
            (&["--limit", "0"][..], "--limit 0: expected"),
            (&["--limit", "-1"], "--limit -1: expected"),
            (&["--limit", "ten"], "--limit ten: expected"),
            (&["--limit"], "--limit needs a value"),
            (&["--repo", "--unit", "kit"], "--repo needs a value"),
            (&["--repo", ""], "--repo needs a value"),
            (&["--repo="], "--repo needs a value"),
            (&["--repo", "-n"], "--repo needs a value"),
            (&["--repo", "bad/name"], "--repo bad/name: expected"),
            (&["--repo=bad/name"], "--repo bad/name: expected"),
            (&["--repo", ".dot"], "--repo .dot: expected"),
            (&["--repo=.dot"], "--repo .dot: expected"),
            (&["--unit", ""], "--unit needs a value"),
            (&["--unit="], "--unit needs a value"),
            (&["--unit", "-n"], "--unit needs a value"),
            (&["--unit=-n"], "--unit -n: expected"),
            (&["--unit=--bogus"], "--unit --bogus: expected"),
            (&["--unit", "bad/name"], "--unit bad/name: expected"),
            (&["bad/name"], "UNIT bad/name: expected"),
            (&[""], "UNIT needs a value"),
            (&["--platform", "amiga"], "--platform amiga: expected"),
            (
                &["--platform", "linux-sparc"],
                "--platform linux-sparc: expected",
            ),
            (&["--platform"], "--platform needs a value"),
            (&["--repo", "a", "--repo", "a"], "--repo is given twice"),
            (&["--unit", "a", "--unit", "b"], "--unit is given twice"),
            (&["kit", "app"], "UNIT is given twice"),
            (&["kit", "--unit", "kit"], "--unit is given twice"),
            (&["--unit", "kit", "app"], "UNIT is given twice"),
            (
                &["--platform", "linux", "--platform", "macos"],
                "--platform is given twice",
            ),
            (&["--limit", "1", "--limit", "2"], "--limit is given twice"),
            (&["--flaky"], "unknown option --flaky"),
            (&["-n", "3"], "unknown option -n"),
            (&["-"], "unknown option -"),
        ] {
            let args: Vec<_> = args.iter().map(|a| a.to_string()).collect();
            let why = client(&op, "speed", &args, None).await.unwrap_err();
            assert!(why.is::<Usage>(), "{args:?}: {why:#}");
            assert!(why.to_string().starts_with(want), "{args:?}: {why:#}");
        }
    }

    /// hgl-ai#5451
    #[tokio::test]
    async fn resources_renders_table_handles_empty_and_refuses_bad_args() {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(false));
        let builder = hub.connect("builder");
        let op = hub.connect("operator");

        let empty = client(&op, "resources", &[], None).await.unwrap();
        assert_eq!(empty.value, json!([]));
        assert_eq!(empty.text, "no builder resources\n");
        assert!(
            client(&op, "resources", &["build-1".into()], None)
                .await
                .is_err()
        );

        let parse = |raw: &str| serde_json::from_str::<Value>(raw).unwrap();
        let build_2 = parse(include_str!(
            "../../../contracts/builder/doc.builder.resources.v1.examples/ok/in-force.json"
        ));
        let build_3 = parse(include_str!(
            "../../../contracts/builder/doc.builder.resources.v1.examples/ok/no-pool.json"
        ));
        builder
            .doc_create(&format!("{IN_FORCE}build-3"), build_3.clone())
            .await
            .unwrap();
        builder
            .doc_create(&format!("{IN_FORCE}build-2"), build_2.clone())
            .await
            .unwrap();

        let all = client(&op, "resources", &[], None).await.unwrap();
        assert_eq!(all.value, json!([build_2, build_3]));
        assert!(all.text.starts_with("HOST"));
        assert!(all.text.contains("build-2"));
        assert!(all.text.contains("116G"));
        assert!(all.text.contains("build-3"));

        let one = client(&op, "resources", &["build-2".into()], None)
            .await
            .unwrap();
        assert_eq!(one.value, json!([build_2]));
        assert!(one.text.contains("build-2"));
        assert!(!one.text.contains("build-3"));

        for args in [&["--bad"][..], &["build-2", "build-3"], &["BAD_HOST"]] {
            let args: Vec<_> = args.iter().map(|a| a.to_string()).collect();
            let why = client(&op, "resources", &args, None).await.unwrap_err();
            assert!(why.is::<Usage>(), "{args:?}: {why:#}");
        }
    }

    /// hgl-ai#5451: text table by default, preserved JSON shape under `--json`.
    #[tokio::test]
    async fn speed_and_resources_distinguish_text_and_json_output() {
        use hgl_ai_kit::command;

        let (hub, _, relay) = turn().await;
        let builder = hub.connect("builder");
        let build_row = json!({
            "v": 1, "id": BUILT, "repo": "demo", "unit": "demo", "purpose": "ready",
            "host": "host-a", "platform": "linux", "arch": "x86_64", "executor": "local",
            "status": "pass", "started_at": "20261218T160000Z", "wall_ms": 2500,
            "log_dir": "", "steps": []
        });
        builder
            .doc_create(&format!("doc.builder.build.{BUILT}"), build_row)
            .await
            .unwrap();
        let res_row: Value = serde_json::from_str(include_str!(
            "../../../contracts/builder/doc.builder.resources.v1.examples/ok/in-force.json"
        ))
        .unwrap();
        builder
            .doc_create(&format!("{IN_FORCE}build-2"), res_row.clone())
            .await
            .unwrap();

        let run = async |args: &[&str]| {
            let env = relay.env();
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            tokio::task::spawn_blocking(move || {
                let mut ctx = command::parse(&args, &mut std::io::empty()).unwrap();
                ctx.host_file = Some("no-such-host-file.toml".into());
                ctx.env = env;
                let mut out = Vec::new();
                let mut err = Vec::new();
                let code = command::run_parsed(
                    &Build,
                    &args,
                    Ok(ctx),
                    &mut std::io::empty(),
                    &mut out,
                    &mut err,
                );
                (
                    code,
                    String::from_utf8(out).unwrap(),
                    String::from_utf8(err).unwrap(),
                )
            })
            .await
            .unwrap()
        };

        let (code, text, err) = run(&["build", "speed"]).await;
        assert_eq!(code, command::EXIT_OK, "{err}");
        assert!(text.starts_with("GROUP"), "{text}");
        assert!(text.contains("demo/demo/linux-x86_64"), "{text}");
        assert!(text.contains("2.5s"), "{text}");
        assert!(serde_json::from_str::<Value>(&text).is_err());

        let (code, raw, err) = run(&["build", "speed", "--json"]).await;
        assert_eq!(code, command::EXIT_OK, "{err}");
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            parsed,
            json!({
                "demo/demo/linux-x86_64": {
                    "count": 1, "median_ms": 2500.0, "p90_ms": 2500, "hosts": ["host-a"]
                }
            })
        );

        let (code, text, err) = run(&["builder", "resources"]).await;
        assert_eq!(code, command::EXIT_OK, "{err}");
        assert!(text.starts_with("HOST"), "{text}");
        assert!(text.contains("build-2"), "{text}");
        assert!(text.contains("116G"), "{text}");
        assert!(serde_json::from_str::<Value>(&text).is_err());

        let (code, raw, err) = run(&["builder", "resources", "--json"]).await;
        assert_eq!(code, command::EXIT_OK, "{err}");
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, json!([res_row]));

        let (code, out, err) = run(&["build", "speed", "--bogus"]).await;
        assert_eq!(code, command::EXIT_USAGE);
        assert!(out.is_empty());
        assert!(err.contains("unknown option --bogus"), "{err}");

        let (code, out, err) = run(&["builder", "resources", "--bogus"]).await;
        assert_eq!(code, command::EXIT_USAGE);
        assert!(out.is_empty());
        assert!(err.contains("builder resources [HOST]"), "{err}");
    }

    /// hgl-ai#4390: the bridge refuses a turn the builder's control record.
    #[tokio::test]
    async fn a_status_in_a_turn_reads_the_build_alone() {
        let (hub, _, relay) = turn().await;
        hub.reads("bridge", &["doc.builder.build.>".to_owned()]);
        let builder = hub.connect("builder");
        let control = "doc.builder.control.host-a";
        let drained = json!({"state":"draining"});
        builder.doc_create(control, drained).await.unwrap();
        let name = format!("doc.builder.build.{BUILT}");
        for (status, way) in [("queued", "end"), ("pass", "fresh")] {
            let row = json!({"id":BUILT,"host":"host-a","status":status});
            crate::service::replace(&builder, &name, row).await.unwrap();
            let shown = command(relay.env(), &["status", BUILT]).await.unwrap();
            assert_eq!(shown.value["status"], status);
            let want = format!("hgl-ai build override {way} {BUILT} --reason TEXT");
            assert_eq!(shown.value["way_out"], want);
        }
        assert!(hub.refused_reads().is_empty());
        // The control: the relay's bridge has no right to it.
        assert!(hub.connect("bridge.host-a").doc_get(control).await.is_err());
    }

    /// hgl-ai#3674
    #[tokio::test]
    async fn an_again_in_a_turn_with_no_answer_names_its_id() {
        let (hub, clock, relay) = turn().await;
        let late = async {
            hub.until(|h| !h.stored().is_empty()).await;
            clock.advance(chrono::Duration::seconds(61));
        };
        let (done, ()) = tokio::join!(command(relay.env(), &["again", BUILT]), late);
        let id = hub.stored()[0].decode().unwrap().env.id;
        let why = done.unwrap_err().to_string();
        assert_eq!(why, format!("outcome unknown for {id}"));
    }

    /// hgl-ai#3674
    #[tokio::test]
    async fn an_override_in_a_turn_is_not_sent() {
        let (hub, _, relay) = turn().await;
        let args = [
            "override",
            "tree-remove",
            "host-b=demo=12",
            "--reason",
            "done",
        ];
        let why = command(relay.env(), &args).await.unwrap_err().to_string();
        assert!(why.contains("to the host host-b"), "{why}");
        assert!(relay.exchanges().is_empty());
        assert!(hub.stored().is_empty());
    }

    /// hgl-ai#4334
    #[tokio::test]
    async fn help_reads_no_host_file_and_no_hub_setting() {
        let unusable = BTreeMap::from([("HGL_AI_RELAY".into(), "nothing".into())]);
        for env in [BTreeMap::new(), unusable.clone()] {
            for flag in ["--help", "-h"] {
                let done = command(env.clone(), &[flag]).await.unwrap();
                assert_eq!(done.text, HELP);
            }
        }
        // The control: another command does read it.
        let why = command(unusable, &["status", BUILT]).await.unwrap_err();
        assert!(why.to_string().contains("HGL_AI_RELAY"), "{why}");
        assert!(command(BTreeMap::new(), &["status", BUILT]).await.is_err());
    }
    fn hub() -> (
        hgl_ai_kit::hub::memory::MemoryHub,
        hgl_ai_kit::clock::ScriptedClock,
    ) {
        let (hub, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(true));
        (hub, clock)
    }
    fn host_a(root: &std::path::Path) -> Settings {
        let mut cfg: Settings = serde_json::from_value(json!({"host":"host-a","root":root,
"tree":"unused","checks":"unused",
            "toolchain":"example"}))
        .unwrap();
        cfg.script = Some(Default::default());
        cfg
    }
    /// hgl-ai#3132
    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn each_start_gives_the_boot_of_the_host() {
        let hub = hgl_ai_kit::hub::memory::MemoryHub::new(Arc::new(UtcClock));
        hub.rights(&crate::rights(true));
        let root = tempfile::tempdir().unwrap();
        let builder = Arc::new(hub.connect("builder.host-a"));
        let ups = |hub: &hgl_ai_kit::hub::memory::MemoryHub| {
            let mut stored = hub.stored();
            stored.retain(|s| s.subject == "evt.builder.up");
            stored
        };
        // The system can correct the time of its boot between two reads.
        let mut boots = vec![way::boot().unwrap()];
        for start in 1..=2 {
            let mut cfg = host_a(root.path());
            cfg.script = None;
            let service = serve(builder.clone(), cfg, stream::pending());
            let stop = async {
                hub.until(|h| ups(h).len() == start).await;
                control(builder.as_ref(), "host-a", "handover")
                    .await
                    .unwrap();
            };
            tokio::join!(service, stop).0.unwrap();
            boots.push(way::boot().unwrap());
        }
        for up in ups(&hub) {
            let body = up.decode().unwrap().body;
            let boot = hgl_ai_kit::clock::parse_stamp(body["boot"].as_str().unwrap()).unwrap();
            assert!(boots.contains(&boot), "{boot} is not of {boots:?}");
        }
    }
    /// hgl-ai#4090: the host file has a bad table, and a request waits already.
    #[tokio::test(start_paused = true)]
    async fn a_standby_returns_its_first_request_after_the_last_good_wait() {
        use hgl_ai_kit::hub::memory::Ev;
        let (hub, _) = hub();
        hub.unit("bridge", "bridge", true);
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("host.toml");
        std::fs::write(&file, "[builder.waits]\nstandby_return = '0s'\n").unwrap();
        let mut cfg = host_a(root.path());
        cfg.waits = Live::of(file);
        let lock = root.path().join("builder.lock");
        let _other = crate::lock::FileLock::try_lock(&lock).unwrap().unwrap();
        let builder = Arc::new(hub.connect("builder.host-a"));
        let last = json!({"owner":1,"in_force":{"standby_return":"9s"}});
        let name = waits_doc("host-a");
        builder.doc_create(&name, last).await.unwrap();

        let bridge = hub.connect("bridge.host-a");
        let until = bridge.clock().now() + chrono::Duration::hours(1);
        let ask = json!({"id":"20261218-163500-4c2a19","step":null});
        let ask = Draft::new("req.builder.log", ask);
        let asked = tokio::spawn(async move { bridge.request(ask, until).await });
        let sent = |h: &hgl_ai_kit::hub::memory::MemoryHub| {
            let mut stored = h.stored().into_iter();
            stored.find(|s| s.by.as_deref() == Some("bridge.host-a"))
        };
        hub.until(|h| sent(h).is_some()).await;
        let place = sent(&hub).unwrap().place;

        let read = hub.gate(&format!("get:{name}"));
        let mut served = std::pin::pin!(serve(builder, cfg, stream::pending()));
        tokio::select! {
            ended = &mut served => panic!("{:?}", ended.err()),
            () = read.reached() => {}
        }
        assert!(hub.stored().iter().all(|s| s.subject != "evt.builder.up"));
        assert!(hub.events(&place).is_empty());
        read.open();
        tokio::select! {
            ended = &mut served => panic!("{:?}", ended.err()),
            () = hub.until(|h| !h.events(&place).is_empty()) => {}
        }
        let wait = std::time::Duration::from_secs(9);
        assert_eq!(hub.events(&place), [Ev::Nak(wait)]);
        asked.abort();
    }
    /// hgl-ai#3027, hgl-ai#3940
    #[tokio::test(start_paused = true)]
    async fn serve_goes_on_after_a_hub_error_that_ended_its_requests() {
        for control_state in ["handover", "retired"] {
            let (hub, clock) = hub();
            hub.unit("bridge", "bridge", true);
            let root = tempfile::tempdir().unwrap();
            let cfg = host_a(root.path());
            let builder = Arc::new(hub.connect("builder.host-a"));
            let service = serve(builder.clone(), cfg, stream::pending());
            let bridge = hub.connect("bridge.host-a");
            let ask = async || {
                let draft = Draft::new(
                    "req.builder.log",
                    json!({"id":"20261218-163500-4c2a19","step":null}),
                );
                let until = bridge.clock().now() + chrono::Duration::hours(30);
                let answer = bridge.request(draft, until).await.unwrap();
                assert!(matches!(answer, Answer::Reply(_)), "{answer:?}");
            };
            let ups = |h: &hgl_ai_kit::hub::memory::MemoryHub| {
                let stored = h.stored().into_iter();
                stored.filter(|s| s.subject == "evt.builder.up").count()
            };
            let used = async {
                let sign = "doc.builder.sign.host-a";
                let mut signs = builder.doc_watch(sign).await.unwrap();
                signs.next().await.unwrap().unwrap();
                assert_eq!(ups(&hub), 1);
                hub.cut("ack:REQ/1", 0);
                ask().await;
                let time = async {
                    loop {
                        tokio::task::yield_now().await;
                        clock.advance(chrono::Duration::seconds(15));
                    }
                };
                tokio::select! {
                    () = hub.until(|h| ups(h) == 2) => {}
                    () = time => unreachable!(),
                }
                ask().await;
                builder
                    .doc_create("doc.builder.control.host-a", json!({"state":control_state}))
                    .await
                    .unwrap();
            };
            tokio::join!(service, used).0.unwrap();
        }
    }
    /// hgl-ai#5257: a tree list that takes 5 minutes on virtual time reports starting
    /// health at once, takes no work until it ends, and does not fail the start.
    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn a_five_minute_tree_list_reports_starting_health_and_takes_work_after() {
        use hgl_ai_kit::hub::memory::Ev;
        use std::io::{BufRead as _, Write as _};
        use std::os::unix::fs::PermissionsExt as _;

        let (hub, clock) = hub();
        hub.only("req.builder.health", &["operator"]);
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap();
        let [listed_path, release_path] = ["listed", "release"].map(|name| {
            let path = dir.join(name);
            let made = std::process::Command::new("mkfifo").arg(&path).status();
            assert!(made.unwrap().success());
            path
        });
        // Hold both ends open so a child script never blocks on open if the test ends early.
        let [_hold_listed, mut release] = [&listed_path, &release_path].map(|path| {
            std::fs::File::options()
                .read(true)
                .write(true)
                .open(path)
                .unwrap()
        });

        let tree = dir.join("tree");
        let script = format!(
            "#!/bin/sh\n\
             if [ \"$1\" = list ]; then\n\
               if mkdir '{}' 2>/dev/null; then\n\
                 printf 'listed\\n' > '{}'\n\
                 read -r _ < '{}'\n\
               fi\n\
               printf '[]\\n'\n\
               exit 0\n\
             fi\n\
             printf '{{\"error\":\"stub\"}}\\n'\n\
             exit 1\n",
            dir.join("listed-once").display(),
            listed_path.display(),
            release_path.display(),
        );
        std::fs::write(&tree, script).unwrap();
        std::fs::set_permissions(&tree, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut cfg = host_a(&dir.join("service"));
        cfg.script = None;
        cfg.tree = tree;
        let builder = Arc::new(hub.connect("builder.host-a"));
        let sign_doc = "doc.builder.sign.host-a";
        // Pre-existing queued build on an active host must not start until `tree list` ends.
        let queued_id = "20261218-163500-4c2a18";
        let queued_doc = format!("doc.builder.build.{queued_id}");
        let queued_row = json!({
            "v": 1,
            "id": queued_id,
            "repo": "demo",
            "unit": "demo",
            "purpose": "artifact",
            "host": "host-a",
            "platform": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "executor": "local",
            "status": "queued",
            "head": "1".repeat(40),
            "started_at": "20261218T163500Z",
            "log_dir": "",
            "steps": [],
            "asked": {
                "request": {
                    "env": {"id": "ask-queued"},
                    "body": {
                        "id": queued_id,
                        "repo": "demo",
                        "unit": "demo",
                        "purpose": "artifact",
                        "head": "1".repeat(40),
                    },
                },
            },
        });
        builder.doc_create(&queued_doc, queued_row).await.unwrap();
        let operator = hub.connect("operator");
        let (stop, stops) = futures::channel::mpsc::unbounded();
        let mut served = std::pin::pin!(serve(builder.clone(), cfg, stops));

        let listed = tokio::task::spawn_blocking(move || {
            let mut line = String::new();
            let mut file = std::io::BufReader::new(std::fs::File::open(listed_path).unwrap());
            file.read_line(&mut line).unwrap();
            line
        });
        tokio::select! {
            ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
            line = listed => assert_eq!(line.unwrap(), "listed\n"),
        }

        let health = async || {
            let draft = Draft::new("req.builder.health", json!({})).host("host-a");
            let guard = std::time::Duration::from_secs(10);
            let until = operator.clock().now() + chrono::Duration::seconds(90);
            let asked = operator.request(draft, until);
            // test-sleeps: exception: hang guard around health reply while tree list blocks in spawn_blocking
            let answer = tokio::time::timeout(guard, asked)
                .await
                .expect("builder gave no health report while tree list was blocked")
                .unwrap();
            let Answer::Reply(reply) = answer else {
                panic!("builder gave no health report within 90s");
            };
            let (_, reply) = Reply::of(&reply.body).unwrap();
            assert_eq!(reply.state, State::Done, "{reply:?}");
            reply.value.unwrap()
        };
        let is_starting = |report: &Value| {
            let checks = report["checks"].as_array().unwrap();
            assert!(checks.iter().all(|c| c["level"] == "ok"), "{report}");
            let starting =
                |c: &Value| c["name"] == "starting" && c["detail"] == "reads the working copies";
            checks.iter().any(starting)
        };

        // Health is reported before `tree list` ends; no sign is written and queued work waits.
        let report = tokio::select! {
            ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
            report = health() => report,
        };
        assert!(is_starting(&report), "{report}");
        assert!(builder.doc_get(sign_doc).await.unwrap().is_none());
        let queued = builder.doc_get(&queued_doc).await.unwrap().unwrap();
        assert_eq!(queued.value["status"], "queued", "{}", queued.value);

        // Work sent while `tree list` runs is returned and not admitted.
        let build_id = "20261218-163500-4c2a19";
        let build_doc = format!("doc.builder.build.{build_id}");
        let until = operator.clock().now() + chrono::Duration::minutes(10);
        let ask = Draft::new(
            "req.builder.run",
            json!({
                "id": build_id,
                "repo": "demo",
                "head": "1".repeat(40),
                "purpose": "artifact",
                "unit": "demo",
                "cold": true,
                "measurement": false,
                "platform": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
            }),
        )
        .v(2)
        .host("host-a");
        let asker = operator.clone();
        let asked = tokio::spawn(async move { asker.request(ask, until).await });
        let sent = |h: &hgl_ai_kit::hub::memory::MemoryHub| {
            let mut stored = h.stored().into_iter();
            stored.find(|s| s.decode().is_ok_and(|m| m.env.kind == "req.builder.run"))
        };
        tokio::select! {
            ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
            () = hub.until(|h| sent(h).is_some()) => {}
        }
        let place = sent(&hub).unwrap().place;
        let wait = std::time::Duration::from_secs(2);
        tokio::select! {
            ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
            () = hub.until(|h| h.events(&place).len() == 1) => {}
        }
        assert_eq!(hub.events(&place), [Ev::Nak(wait)]);
        assert!(builder.doc_get(&build_doc).await.unwrap().is_none());

        // Five virtual minutes pass while `tree list` is still running: start does not fail,
        // health still reports starting, queued work still waits, and new work is returned.
        clock.advance(chrono::Duration::minutes(5));
        tokio::select! {
            ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
            () = hub.until(|h| h.events(&place).len() == 2) => {}
        }
        assert_eq!(hub.events(&place), [Ev::Nak(wait), Ev::Nak(wait)]);
        assert!(builder.doc_get(&build_doc).await.unwrap().is_none());
        assert!(builder.doc_get(sign_doc).await.unwrap().is_none());
        let queued = builder.doc_get(&queued_doc).await.unwrap().unwrap();
        assert_eq!(queued.value["status"], "queued", "{}", queued.value);
        let report = tokio::select! {
            ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
            report = health() => report,
        };
        assert!(is_starting(&report), "{report}");

        // Once `tree list` finishes, health switches to `executor`, queued work starts, and
        // incoming work is accepted.
        let mut signs = builder.doc_watch(sign_doc).await.unwrap();
        let mut watch = builder.doc_watch(&queued_doc).await.unwrap();
        release.write_all(b"go\n").unwrap();
        tokio::select! {
            ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
            sign = signs.next() => { sign.unwrap().unwrap(); }
        }
        let report = tokio::select! {
            ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
            report = health() => report,
        };
        assert!(!is_starting(&report), "{report}");
        let checks = report["checks"].as_array().unwrap();
        let is_executor =
            |c: &Value| c["name"] == "executor" && c["level"] == "ok" && c["detail"] == "host-a";
        assert!(checks.iter().any(is_executor), "{report}");
        let started =
            async { while watch.next().await.unwrap().unwrap().value["status"] == "queued" {} };
        tokio::select! {
            ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
            () = started => {}
        }

        clock.advance(chrono::Duration::seconds(2));
        let answer = tokio::select! {
            ended = &mut served => panic!("serve ended early: {:?}", ended.err()),
            answer = asked => answer.unwrap().unwrap(),
        };
        let Answer::Reply(reply) = answer else {
            panic!("expected reply after startup: {answer:?}");
        };
        let (_, reply) = Reply::of(&reply.body).unwrap();
        assert_eq!(reply.state, State::Accepted, "{reply:?}");
        assert_eq!(reply.value, Some(json!({"id": build_id})));
        assert!(builder.doc_get(&build_doc).await.unwrap().is_some());

        stop.unbounded_send(()).unwrap();
        served.await.unwrap();
    }
    #[tokio::test(start_paused = true)]
    async fn only_the_service_user_can_write_local_controls() {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(false));
        let builder = hub.connect("builder");
        let key = "doc.builder.control.host-a";
        let denied = control(&hub.connect("operator"), "host-a", "drain")
            .await
            .err()
            .unwrap();
        assert!(denied.to_string().contains("service user"));
        assert!(builder.doc_get(key).await.unwrap().is_none());
        for (cmd, state) in [
            ("drain", "draining"),
            ("resume", "active"),
            ("handover", "handover"),
            ("retire", "retired"),
        ] {
            control(&builder, "host-a", cmd).await.unwrap();
            assert_eq!(
                builder.doc_get(key).await.unwrap().unwrap().value["state"],
                state
            );
        }
    }

    const RECORD: &str = "0f6b1c2d3e4a59687788990a1b2c3d4e";

    /// hgl-ai#4390
    #[tokio::test(start_paused = true)]
    async fn any_builder_may_take_a_retire_or_a_resume() {
        use futures::FutureExt;
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(true));
        hub.only("req.builder.override", &["operator"]);
        let op = hub.connect("operator");
        for way in ["retire", "resume"] {
            let args = [way, "host-a", "--reason", "its disk"].map(String::from);
            let asked = client(&op, "override", &args, None).now_or_never();
            assert!(asked.is_none());
            let request = hub.stored().last().unwrap().decode().unwrap();
            assert_eq!(request.env.host, None);
            let want = json!({"way":way,"item":{"id":"host-a"},"reason":"its disk"});
            assert_eq!(request.body, want);
        }
    }

    /// hgl-ai#4390: no peer has the record, so to retire the host settles nothing.
    #[test]
    fn a_settle_without_an_answer_needs_the_builder_of_its_host() {
        let why = unanswered("override", "settle", "o-1", "");
        assert!(why.contains("ask again with --id o-1"), "{why}");
        assert!(why.contains("start it first"), "{why}");
        assert!(!why.contains("retire"), "{why}");
        let why = unanswered("override", "end", "o-1", "");
        assert!(why.contains("override retire HOST"), "{why}");
        assert_eq!(unanswered("run", "", "o-1", ""), "outcome unknown for o-1");
    }

    /// hgl-ai#4390: the host's own command replaces what an override wrote.
    #[tokio::test]
    async fn a_host_command_keeps_that_an_override_was_done() {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(true));
        let h = hub.connect("builder.host-a");
        let plan = "doc.builder.steer.o1";
        h.doc_create(plan, json!({"state":"active"})).await.unwrap();
        let wrote = json!({"state":"active","override":"o1"});
        let key = "doc.builder.control.host-a";
        let at = h.doc_create(key, wrote).await.unwrap();
        for cmd in ["drain", "retire"] {
            control(&h, "host-a", cmd).await.unwrap();
            let plan = h.doc_get(plan).await.unwrap().unwrap().value;
            assert_eq!(plan["revision"], at.0, "{cmd}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn operator_requests_are_addressed_before_publication() {
        use futures::FutureExt;
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(true));
        hub.only("req.builder.override", &["operator"]);
        let builder = hub.connect("builder.host-a");
        let op = hub.connect("operator");
        let source = "20261218-160000-7a6b5c";
        let copy = "20261218-160000-7a6b5d";
        builder
            .doc_create(
                &format!("doc.builder.build.{source}"),
                json!({"id":source,"host":"host-a"}),
            )
            .await
            .unwrap();
        builder
            .doc_create(
                &format!("doc.builder.build.{copy}"),
                json!({"id":copy,"host":"host-b","reused":{"from":source}}),
            )
            .await
            .unwrap();
        for (cmd, args, host) in [
            (
                "override",
                vec!["tree-remove", "host-b=demo=12", "--reason", "done"],
                "host-b",
            ),
            (
                "override",
                vec!["settle", RECORD, "--host", "host-b", "--reason", "gone"],
                "host-b",
            ),
            ("override", vec!["end", copy, "--reason", "stop"], "host-b"),
            (
                "override",
                vec!["end", copy, "--host", "host-a", "--reason", "removed"],
                "host-a",
            ),
            (
                "override",
                vec!["fresh", copy, "--reason", "rerun"],
                "host-a",
            ),
            (
                "override",
                vec!["without", copy, "lint", "--reason", "omit"],
                "host-a",
            ),
            (
                "recipe",
                vec!["activate", "demo", "--host", "host-b"],
                "host-b",
            ),
            (
                "override",
                vec!["recipe", "demo", "--host", "host-a", "--reason", "update"],
                "host-a",
            ),
            (
                "recipe",
                vec![
                    "activate",
                    "repository",
                    "--repo",
                    "hgl_std",
                    "--host",
                    "host-b",
                ],
                "host-b",
            ),
        ] {
            let args: Vec<_> = args.into_iter().map(String::from).collect();
            assert!(client(&op, cmd, &args, None).now_or_never().is_none());
            let request = hub.stored().last().unwrap().decode().unwrap();
            assert_eq!(request.env.host.as_deref(), Some(host));
            assert_eq!(request.env.v, 3);
            if let Some(at) = args.iter().position(|a| a == "--repo") {
                assert_eq!(request.body["item"]["repo"], args[at + 1].as_str());
            }
        }
    }

    #[tokio::test]
    async fn a_builder_that_is_down_is_retired_from_another_host() {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(true));
        let cfg: Settings = serde_json::from_value(json!({"host":"host-b","root":"r","tree":"t",
            "checks":"c","toolchain":"x",
            "peers":{"host-a":{"platform":"linux","arch":"x86_64"}}}))
        .unwrap();
        let host = |cmd: &str, args: &[&str]| {
            let args: Vec<_> = args.iter().map(|s| s.to_string()).collect();
            control_host(&cfg, cmd, &args).map(str::to_owned)
        };
        assert_eq!(host("retire", &[]).unwrap(), "host-b");
        assert!(host("retire", &["--host", "host-c"]).is_err());
        assert!(host("handover", &["--host", "host-a"]).is_err());
        let down = host("retire", &["--host", "host-a"]).unwrap();
        let h = hub.connect("builder.host-b");
        control(&h, &down, "retire").await.unwrap();
        let d = h.doc_get("doc.builder.control.host-a").await.unwrap();
        assert_eq!(d.unwrap().value["state"], "retired");
    }

    #[test]
    fn operator_ways_use_the_request_shape() {
        let parse =
            |args: &[&str]| override_body(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        let (b, _) = parse(&["tree-remove", "host-a=demo=7", "--reason", "done"]).unwrap();
        assert_eq!(b["item"], json!({"id":"host-a=demo=7","host":"host-a"}));
        let (b, _) = parse(&[
            "without",
            "20261218-160000-7a6b5c",
            "lint",
            "--reason",
            "broken lint",
        ])
        .unwrap();
        assert_eq!(b["value"], "lint");
        let (b, _) = parse(&[
            "recipe",
            "repository",
            "--repo",
            "hgl_std",
            "--reason",
            "new",
        ])
        .unwrap();
        assert_eq!(b["item"], json!({"id":"repository","repo":"hgl_std"}));
        let again = [
            "end",
            "20261218-160000-7a6b5c",
            "--reason",
            "stuck",
            "--thread",
            "c-1",
        ];
        let more = ["--id", "o-1", "--host", "host-b"];
        let (b, asked) = parse(&[&again[..], &more].concat()).unwrap();
        assert_eq!(b["thread"], "c-1");
        assert_eq!(b["item"], json!({"id":"20261218-160000-7a6b5c"}));
        let (id, to) = (Some("o-1".into()), Some(Some("host-b".into())));
        assert_eq!(asked, Asked { id, to });
        let (_, asked) = parse(&[&again[..], &["--any-host", "--id", "o-1"]].concat()).unwrap();
        assert_eq!(asked.to, Some(None));
        assert_eq!(asked.id.as_deref(), Some("o-1"));
        assert!(parse(&[&again[..], &more, &["--any-host"]].concat()).is_err());
        assert!(b["id"].is_null());
        assert!(parse(&[&again[..], &["--id", "o 1"]].concat()).is_err());
        assert!(parse(&["fresh", "20261218-160000-7a6b5c", "--repo", "hgl_std"]).is_err());
        assert!(parse(&["fresh", "20261218-160000-7a6b5c"]).is_err());
        let (b, _) = parse(&["settle", RECORD, "--host", "host-a", "--reason", "gone"]).unwrap();
        assert_eq!(b["item"], json!({"id":RECORD,"host":"host-a"}));
        assert!(parse(&["settle", RECORD, "--reason", "gone"]).is_err());
        let path = format!("records/{RECORD}");
        assert!(parse(&["settle", &path, "--host", "host-a", "--reason", "gone"]).is_err());
    }

    #[tokio::test]
    async fn override_alone_lists_the_ways_and_sends_nothing() {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(true));
        let done = client(&hub.connect("operator"), "override", &[], None).await;
        let mut own = vec!["end", "fresh", "without", "recipe", "tree-remove"];
        own.extend(["settle", "retire", "resume", "skip", "unskip"]);
        assert_eq!(done.unwrap().value, json!(own));
        assert!(hub.stored().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn an_end_on_a_retired_builder_goes_to_any_other() {
        use futures::FutureExt;
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(true));
        hub.only("req.builder.override", &["operator"]);
        let builder = hub.connect("builder.host-b");
        let op = hub.connect("operator");
        let id = "20261218-160000-7a6b5c";
        let row = json!({"id":id,"host":"host-a","status":"running"});
        builder
            .doc_create(&format!("doc.builder.build.{id}"), row)
            .await
            .unwrap();
        let args = ["end", id, "--reason", "its host is gone"].map(String::from);
        for (state, host) in [("active", Some("host-a")), ("retired", None)] {
            let key = "doc.builder.control.host-a";
            crate::service::replace(&builder, key, json!({"state":state}))
                .await
                .unwrap();
            assert!(
                client(&op, "override", &args, None)
                    .now_or_never()
                    .is_none()
            );
            let request = hub.stored().last().unwrap().decode().unwrap();
            assert_eq!(request.env.host.as_deref(), host, "{state}");
        }
    }

    #[tokio::test]
    async fn status_names_the_way_out_and_shows_an_artifact_that_nobody_has() {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(true));
        let builder = hub.connect("builder.host-a");
        let op = hub.connect("operator");
        let id = |n: usize| format!("20261218-160000-00000{n}");
        let replaced = json!({"by":id(1)});
        for (n, (status, replaced, way)) in [
            ("queued", Value::Null, "override end"),
            ("running", Value::Null, "override end"),
            ("not-run", Value::Null, "again"),
            ("pass", Value::Null, "override fresh"),
            ("fail", replaced, "again"),
        ]
        .into_iter()
        .enumerate()
        {
            let row = json!({"id":id(n),"host":"host-a","status":status,"replaced":replaced});
            builder
                .doc_create(&format!("doc.builder.build.{}", id(n)), row)
                .await
                .unwrap();
            let shown = client(&op, "status", &[id(n)], None).await.unwrap().value;
            let said = shown["way_out"].as_str().unwrap();
            let want = format!("hgl-ai build {way} {}", id(n));
            assert!(said.starts_with(&want), "{status}: {said}");
        }
        // hgl-ai#4390: a former command keeps the checkout, or the builder is stopped.
        let settle = format!(
            "{}{RECORD} --host host-a --reason TEXT",
            crate::exec::launch::SETTLE
        );
        let held = json!({"id":id(5),"host":"host-a","status":"not-run",
            "reason":format!("the checkout is not free: `{settle}` (record")});
        let (said, _) = way_out(&op, &held, None).await.unwrap().unwrap();
        let again = format!("then {settle}, then hgl-ai build again {}", id(5));
        assert!(said.ends_with(&again), "{said}");
        let control = "doc.builder.control.host-a";
        for state in ["draining", "retired"] {
            crate::service::replace(&builder, control, json!({"state":state}))
                .await
                .unwrap();
            for (n, want) in [
                (0, "resume host-a".to_owned()),
                (1, format!("end {}", id(1))),
            ] {
                let shown = client(&op, "status", &[id(n)], None).await.unwrap().value;
                let want = format!("hgl-ai build override {want} --reason TEXT");
                assert_eq!(shown["way_out"], want, "{state}");
            }
        }
        let claim = json!({"host":"host-a","landing":7,"asked":{"event":{"body":{
            "repo":"demo","unit":"release","platform":"linux"}}}});
        builder.doc_create(&claim_doc(&id(9)), claim).await.unwrap();
        let shown = client(&op, "status", &[id(9)], None).await.unwrap().value;
        assert_eq!(
            (&shown["status"], &shown["unit"]),
            (&json!("queued"), &json!("release"))
        );
        assert!(shown["way_out"].as_str().unwrap().contains("override end"));
        let list = client(&op, "list", &["release".into()], None)
            .await
            .unwrap();
        assert_eq!(list.value[0]["id"], json!(id(9)));
        assert!(client(&op, "status", &[id(8)], None).await.is_err());
        // The result of another build, which `fresh` has replaced since.
        let copy = json!({"id":id(7),"host":"host-a","status":"pass","reused":{"from":id(4)}});
        let name = format!("doc.builder.build.{}", id(7));
        builder.doc_create(&name, copy).await.unwrap();
        let shown = client(&op, "status", &[id(7)], None).await.unwrap().value;
        assert_eq!(
            shown["way_out"],
            format!("hgl-ai build again {}", id(7)).as_str()
        );
    }

    /// hgl-ai#4518
    #[tokio::test]
    async fn status_names_a_builder_that_can_act_for_one_that_is_away() {
        let (hub, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(true));
        let builder = hub.connect("builder.host-b");
        let op = hub.connect("operator");
        let id = "20261218-160000-7a6b5c";
        let row = json!({"id":id,"host":"host-a","status":"running"});
        let name = format!("doc.builder.build.{id}");
        builder.doc_create(&name, row).await.unwrap();
        let sign = async |host: &str, holds: u64| {
            let sign = json!({"host":host,"owner":0,"holds_secs":holds,"runs":true});
            let name = format!("doc.builder.sign.{host}");
            crate::service::replace(&builder, &name, sign)
                .await
                .unwrap();
        };
        let end = format!("hgl-ai build override end {id} --reason TEXT");
        let on = format!("{end} --host host-b");
        // The seconds since the last case, who signs then and for how long, and the ways. In
        // the third and the last the sign of host-a is too old, and no later write says so.
        for (after, up, want, if_gone) in [
            (60, vec![("host-b", 60), ("host-a", 60)], &end, None),
            (55, vec![("host-b", 60)], &end, Some(&on)),
            (6, vec![], &end, Some(&on)),
            (14, vec![("host-b", 60)], &on, None),
            (14, vec![("host-a", 60)], &end, None),
            // The sign of host-a is the newest, and that of host-b outlasts it.
            (60, vec![("host-b", 120)], &on, None),
            (1, vec![("host-a", 10)], &end, Some(&on)),
            (11, vec![], &end, Some(&on)),
        ] {
            clock.advance(chrono::Duration::seconds(after));
            for (host, holds) in up {
                sign(host, holds).await;
            }
            let shown = client(&op, "status", &[id.into()], None).await.unwrap();
            assert_eq!(shown.value["way_out"], want.as_str());
            let other = shown.value.get("way_out_if_builder_gone");
            assert_eq!(other, if_gone.map(|way| json!(way)).as_ref());
        }
        // A drained builder that is gone runs nothing after a resume either.
        let control = "doc.builder.control.host-a";
        let drained = json!({"state":"draining"});
        builder.doc_create(control, drained).await.unwrap();
        let row = json!({"id":id,"host":"host-a","status":"queued"});
        crate::service::replace(&builder, &name, row).await.unwrap();
        let shown = client(&op, "status", &[id.into()], None).await.unwrap();
        let resume = "hgl-ai build override resume host-a --reason TEXT";
        assert_eq!(shown.value["way_out"], resume);
        assert_eq!(shown.value["way_out_if_builder_gone"], on.as_str());
    }

    /// hgl-ai#5576: `build status` renders a human-readable summary without `--json` and
    /// preserves the raw JSON record byte-for-byte under `--json`.
    #[tokio::test]
    async fn status_renders_human_summary_without_json_and_preserves_json_output() {
        use hgl_ai_kit::command;

        let (hub, _, relay) = turn().await;
        let builder = hub.connect("builder");
        let run = async |args: &[&str]| {
            let env = relay.env();
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            tokio::task::spawn_blocking(move || {
                let mut ctx = command::parse(&args, &mut std::io::empty()).unwrap();
                ctx.host_file = Some("no-such-host-file.toml".into());
                ctx.env = env;
                let mut out = Vec::new();
                let mut err = Vec::new();
                let code = command::run_parsed(
                    &Build,
                    &args,
                    Ok(ctx),
                    &mut std::io::empty(),
                    &mut out,
                    &mut err,
                );
                (
                    code,
                    String::from_utf8(out).unwrap(),
                    String::from_utf8(err).unwrap(),
                )
            })
            .await
            .unwrap()
        };

        let cases = [
            (
                "20261218-160100-000001",
                json!({
                    "v": 1, "id": "20261218-160100-000001", "repo": "hgl-ai", "unit": "builder",
                    "purpose": "artifact", "host": "host-a", "platform": "linux", "arch": "x86_64",
                    "executor": "local", "status": "queued", "queue_position": 1,
                    "head": "1".repeat(40), "base_sha": "2".repeat(40),
                    "reason": "waiting for checkout", "started_at": "20261218T160100Z",
                    "log_dir": "", "steps": []
                }),
                "QUEUED",
                Some("hgl-ai build override end 20261218-160100-000001 --reason TEXT"),
            ),
            (
                "20261218-160100-000002",
                json!({
                    "v": 1, "id": "20261218-160100-000002", "repo": "hgl-ai", "unit": "builder",
                    "purpose": "gate", "host": "host-a", "platform": "macos", "arch": "aarch64",
                    "executor": "local", "status": "running", "total_steps": 3,
                    "head": "3".repeat(40), "base_sha": "4".repeat(40),
                    "started_at": "20261218T160100Z", "log_dir": "",
                    "steps": [
                        {"name": "fmt", "status": "pass", "wall_ms": 500},
                        {"name": "compile", "status": "running", "wall_ms": 15_000}
                    ]
                }),
                "RUNNING",
                Some("hgl-ai build override end 20261218-160100-000002 --reason TEXT"),
            ),
            (
                "20261218-160100-000003",
                json!({
                    "v": 1, "id": "20261218-160100-000003", "repo": "hgl-ai", "unit": "builder",
                    "purpose": "ready", "host": "host-a", "platform": "linux", "arch": "x86_64",
                    "executor": "local", "status": "pass", "wall_ms": 12_000,
                    "head": "5".repeat(40), "base_sha": "6".repeat(40),
                    "started_at": "20261218T160100Z", "log_dir": "",
                    "steps": [{"name": "compile", "status": "pass", "wall_ms": 12_000}],
                    "files": {"units/builder/unit.toml": "name = \"builder\""}
                }),
                "PASS",
                Some("hgl-ai build override fresh 20261218-160100-000003 --reason TEXT"),
            ),
            (
                "20261218-160100-000004",
                json!({
                    "v": 1, "id": "20261218-160100-000004", "repo": "hgl-ai", "unit": "builder",
                    "purpose": "iterate", "host": "host-a", "platform": "linux", "arch": "x86_64",
                    "executor": "local", "status": "fail", "wall_ms": 8_000,
                    "head": "7".repeat(40), "base_sha": "8".repeat(40),
                    "started_at": "20261218T160100Z", "log_dir": "",
                    "steps": [{"name": "clippy", "status": "fail", "exit": 101, "wall_ms": 8_000}]
                }),
                "FAIL",
                Some("hgl-ai build override fresh 20261218-160100-000004 --reason TEXT"),
            ),
            (
                "20261218-160100-000005",
                json!({
                    "v": 1, "id": "20261218-160100-000005", "repo": "hgl-ai", "unit": "builder",
                    "purpose": "ready", "host": "host-a", "platform": "linux", "arch": "x86_64",
                    "executor": "local", "status": "not-run", "not_run_cause": "invalid-request",
                    "reason": "unknown step bogus", "head": "9".repeat(40),
                    "started_at": "20261218T160100Z", "log_dir": "", "steps": []
                }),
                "NOT-RUN (invalid-request)",
                None,
            ),
            (
                "20261218-160100-000006",
                json!({
                    "v": 1, "id": "20261218-160100-000006", "repo": "hgl-ai", "unit": "builder",
                    "purpose": "ready", "host": "host-a", "platform": "linux", "arch": "x86_64",
                    "executor": "local", "status": "not-run",
                    "reason": "builder offline", "head": "a".repeat(40),
                    "started_at": "20261218T160100Z", "log_dir": "", "steps": []
                }),
                "NOT-RUN",
                Some("hgl-ai build again 20261218-160100-000006"),
            ),
        ];

        for (id, row, want_status, want_way) in cases {
            builder
                .doc_create(&format!("doc.builder.build.{id}"), row.clone())
                .await
                .unwrap();

            let (code, text, err) = run(&["build", "status", id]).await;
            assert_eq!(code, command::EXIT_OK, "{id}: {err}");
            assert!(
                serde_json::from_str::<Value>(&text).is_err(),
                "{id}: {text}"
            );
            assert!(
                text.starts_with(&format!("build {id}  {want_status}")),
                "{text}"
            );
            assert!(text.contains("repo:     hgl-ai\n"), "{text}");
            assert!(text.contains("unit:     builder\n"), "{text}");
            assert!(text.contains("host:     host-a\n"), "{text}");
            if let Some(head) = row["head"].as_str() {
                assert!(text.contains(&format!("commit:   {head}\n")), "{text}");
            }
            if let Some(base) = row["base_sha"].as_str() {
                assert!(text.contains(&format!("base:     {base}\n")), "{text}");
            }
            if want_status == "RUNNING" {
                assert!(text.contains("1 passed, 1 running, 1 pending"), "{text}");
                assert!(text.contains("  compile  running"), "{text}");
            }
            if want_status == "FAIL" {
                assert!(text.contains("  clippy  fail"), "{text}");
                assert!(text.contains("exit 101"), "{text}");
            }
            match want_way {
                Some(way) => assert!(text.contains(&format!("way_out:  {way}\n")), "{text}"),
                None => assert!(!text.contains("way_out:"), "{text}"),
            }

            let (code, raw, err) = run(&["build", "status", id, "--json"]).await;
            assert_eq!(code, command::EXIT_OK, "{id}: {err}");
            let mut expected = row;
            if let Some(way) = want_way {
                expected["way_out"] = json!(way);
            }
            assert_eq!(raw, format!("{expected}\n"), "{id}");
        }
    }

    /// hgl-ai#5611: `build waits` renders a human-readable summary without `--json` and
    /// preserves the hub's JSON document byte-for-byte under `--json`.
    #[tokio::test]
    async fn waits_renders_human_summary_without_json_and_preserves_json_output() {
        use hgl_ai_kit::command;

        struct Fixed(Done);
        impl Command for Fixed {
            fn unit(&self) -> &str {
                "builder"
            }
            fn version(&self) -> &str {
                "0.0.0"
            }
            fn run(&self, _ctx: &Ctx) -> Result<Done> {
                Ok(self.0.clone())
            }
        }

        let run = |done: &Done, args: &[&str]| {
            let raw: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            let ctx = command::parse(&raw, &mut std::io::empty()).unwrap();
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = command::run_parsed(
                &Fixed(done.clone()),
                &raw,
                Ok(ctx),
                &mut std::io::empty(),
                &mut out,
                &mut err,
            );
            (
                code,
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            )
        };

        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(false));
        let builder = hub.connect("builder");

        let missing = waits(&builder, "host-a", &[]).await.unwrap_err();
        assert!(missing.to_string().contains("host-a has shown no waits"));
        let bogus = ["--bogus".into()];
        assert!(waits(&builder, "host-a", &bogus).await.is_err());
        let bad_host = ["--host".into(), "BAD_HOST".into()];
        assert!(waits(&builder, "host-a", &bad_host).await.is_err());

        let empty_doc = json!({
            "owner": 1,
            "in_force": {},
            "refused": "bad\x1b[31m\nconfig"
        });
        builder
            .doc_create(&waits_doc("host-a"), empty_doc.clone())
            .await
            .unwrap();
        let done = waits(&builder, "host-a", &[]).await.unwrap();
        let (code, text, err) = run(&done, &["build", "waits"]);
        assert_eq!(code, command::EXIT_OK, "{err}");
        assert!(serde_json::from_str::<Value>(&text).is_err(), "{text}");
        assert!(text.starts_with("waits on host-a (owner 1)\n"), "{text}");
        assert!(text.contains(r"refused: bad\u{1b}[31m\nconfig"), "{text}");
        assert!(text.contains("no waits in force\n"), "{text}");
        let no_ctrl = text.chars().all(|c| c == '\n' || !c.is_control());
        assert!(no_ctrl, "{text:?}");
        let (code, raw, err) = run(&done, &["build", "waits", "--json"]);
        assert_eq!(code, command::EXIT_OK, "{err}");
        assert_eq!(raw, format!("{empty_doc}\n"));

        let mut populated = serde_json::to_value(crate::waits::Shown::default()).unwrap();
        populated["owner"] = json!(42);
        builder
            .doc_create(&waits_doc("host-b"), populated.clone())
            .await
            .unwrap();
        let args = ["--host".into(), "host-b".into()];
        let done = waits(&builder, "host-a", &args).await.unwrap();
        let (code, text, err) = run(&done, &["build", "waits", "--host", "host-b"]);
        assert_eq!(code, command::EXIT_OK, "{err}");
        assert!(serde_json::from_str::<Value>(&text).is_err(), "{text}");
        assert!(text.starts_with("waits on host-b (owner 42)\n"), "{text}");
        assert!(text.contains("WAIT"), "{text}");
        assert!(text.contains("DURATION"), "{text}");
        assert!(text.contains("fetch_main"), "{text}");
        assert!(text.contains("10m"), "{text}");
        assert!(text.contains("fault_known"), "{text}");
        assert!(text.contains("7d"), "{text}");
        assert!(!text.contains("refused:"), "{text}");
        let (code, raw, err) = run(&done, &["build", "waits", "--host", "host-b", "--json"]);
        assert_eq!(code, command::EXIT_OK, "{err}");
        assert_eq!(raw, format!("{populated}\n"));
    }

    /// hgl-ai#4518: no builder takes the first request, so the kit has no claim of it.
    #[tokio::test(start_paused = true)]
    async fn an_override_that_nobody_has_taken_is_asked_again_as_it_was() {
        use futures::FutureExt;
        let id = "20261218-160000-7a6b5c";
        for (submitted, own) in [(false, false), (true, false), (false, true), (true, true)] {
            let (hub, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
            hub.rights(&crate::rights(true));
            hub.only("req.builder.override", &["operator"]);
            let builder = hub.connect("builder.host-b");
            let op = hub.connect("operator");
            let mut claim = json!({"host":"host-a","landing":7});
            if submitted {
                claim["submission"] = json!({"status":"queued"});
            }
            builder.doc_create(&claim_doc(id), claim).await.unwrap();
            let mut args: Vec<_> = ["end", id, "--reason", "stuck"].map(String::from).into();
            let plain = args.clone();
            if own {
                args.extend(["--id", "o-1"].map(String::from));
            }
            let late = async {
                hub.until(|h| h.stored().len() == 1).await;
                clock.advance(chrono::Duration::minutes(6));
            };
            let (asked, ()) = tokio::join!(client(&op, "override", &args, None), late);
            let why = asked.err().unwrap().to_string();
            let first = hub.stored().last().unwrap().decode().unwrap().env;
            assert_eq!(first.host.as_deref(), submitted.then_some("host-a"));
            // Another builder has it by now.
            let row = json!({"id":id,"host":"host-c","status":"queued"});
            let name = format!("doc.builder.build.{id}");
            builder.doc_create(&name, row).await.unwrap();
            // As the operator is told.
            let (_, advice) = why.split_once("ask again with ").unwrap();
            let (advice, _) = advice.split_once(". ").unwrap();
            let mut args = plain;
            args.extend(advice.split(' ').map(String::from));
            let asked = client(&op, "override", &args, None).now_or_never();
            assert!(asked.is_none(), "another request: {advice}");
            assert_eq!(hub.stored().len(), 1);
        }
        assert_eq!(id_host("skip-1"), None);
        assert_eq!(id_host("release-of-the-first-week-of-may-any"), None);
    }

    /// hgl-ai#4518: an ID that only looks like one of this command.
    #[tokio::test(start_paused = true)]
    async fn the_kits_record_of_a_request_outweighs_its_id() {
        use futures::FutureExt;
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&crate::rights(true));
        hub.only("req.builder.override", &["operator"]);
        let builder = hub.connect("builder.host-b");
        let op = hub.connect("operator");
        let id = format!("{}-any", "0".repeat(32));
        let name = format!("doc.builder.override-claim.{id}");
        let kept = json!({"env":{"host":"host-a"}});
        builder.doc_create(&name, kept).await.unwrap();
        let ask = |to: &[&str]| {
            let args = [
                "end",
                "20261218-160000-7a6b5c",
                "--reason",
                "stuck",
                "--id",
                &id,
            ];
            let args: Vec<_> = args.iter().chain(to).map(|s| s.to_string()).collect();
            client(&op, "override", &args, None).now_or_never()
        };
        for to in [&[] as &[&str], &["--host", "host-a"]] {
            assert!(ask(to).is_none());
            let sent = hub.stored().last().unwrap().decode().unwrap();
            assert_eq!(sent.env.host.as_deref(), Some("host-a"));
        }
        let why = ask(&["--any-host"]).unwrap().err().unwrap().to_string();
        assert!(why.starts_with("that request went to host-a"), "{why}");
    }

    /// hgl-ai#4518: what the hub has of the item changes between the two requests.
    #[tokio::test(start_paused = true)]
    async fn an_override_that_is_asked_again_goes_where_it_went_first() {
        use futures::FutureExt;
        let id = "20261218-160000-7a6b5c";
        for (taken, host, first) in [
            (false, None, None),
            (true, None, Some("host-a")),
            (true, Some("host-b"), Some("host-b")),
        ] {
            let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
            hub.rights(&crate::rights(true));
            hub.only("req.builder.override", &["operator"]);
            let builder = hub.connect("builder.host-b");
            let op = hub.connect("operator");
            let mut claim = json!({"host":"host-a","landing":7});
            if taken {
                // Its builder was lost before it created the build.
                claim["submission"] = json!({"status":"queued"});
            }
            let name = claim_doc(id);
            builder.doc_create(&name, claim).await.unwrap();
            let ask = async |host: Option<&str>| {
                let mut args = vec!["end", id, "--reason", "stuck", "--id", "o-1"];
                args.extend(host.into_iter().flat_map(|host| ["--host", host]));
                let args: Vec<_> = args.into_iter().map(String::from).collect();
                // It waits for the answer: the hub took it as the same request.
                let asked = client(&op, "override", &args, None).now_or_never();
                assert!(asked.is_none());
                hub.stored().last().unwrap().decode().unwrap()
            };
            let request = ask(host).await;
            assert_eq!(request.env.host.as_deref(), first);
            // As the kit does when a builder takes the request.
            let kept = json!({"env":request.env.fixed(),"body":request.body});
            let name = "doc.builder.override-claim.o-1";
            builder.doc_create(name, kept).await.unwrap();
            let row = json!({"id":id,"host":"host-c","status":"queued"});
            let name = format!("doc.builder.build.{id}");
            builder.doc_create(&name, row).await.unwrap();
            assert_eq!(ask(None).await.env.host.as_deref(), first);
            assert_eq!(hub.stored().len(), 1);
        }
    }
}
