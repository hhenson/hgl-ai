//! Command front end. A run returns its accepted id. Results arrive on
//! the hub, including the note that starts the next turn.
use crate::{
    build::{Platform, StepStatus, check_build_id, check_repo, new_build_id},
    lane::{Lane, Settings},
    service::{Tester, Worker, records, resources, resources::IN_FORCE, way_out},
};
use anyhow::{Context, Result, bail, ensure};
use futures::{Stream, StreamExt, stream};
use hgl_ai_kit::{
    Answer, Draft, Hub, Reply, Running, State, UtcClock,
    command::{self, Command, Ctx, Done},
    hub::{
        log::{self, LogContent},
        nats::NatsHub,
    },
    settings::{self, HubSettings},
    testing::player::Contracts,
    way::{self, SKIP, UNSKIP},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    task::Poll,
};
pub struct Test;
/// What `--help` prints.
const HELP: &str = "\
hgl-ai test COMMAND [--json]
status RUN                                  a run, and the command that gets past its state
list [UNIT] [--repo REPO] [--status STATUS] [--platform PLATFORM] [--host HOST]
     [--purpose PURPOSE] [--limit N]        the runs
speed [UNIT] [--platform PLATFORM]          the times of the runs that passed
flakes [UNIT] [--repo REPO] [--unit UNIT] [--platform PLATFORM] [--step STEP] [--limit N]
                                            how often each test gives another result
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
serve --service                             run under the Windows service control manager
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
        if cmd == "list" {
            parse_list_args(args)?;
        } else if cmd == "speed" {
            parse_speed_args(args)?;
        } else if cmd == "flakes" {
            parse_flakes_args(args)?;
        } else if cmd == "resources" {
            parse_resources_args(args)?;
        }
        if cmd == "serve" {
            #[cfg(windows)]
            if args == ["--service"] {
                // The kit has parsed --host-file. Dispatch on the main thread,
                // before creating a runtime or opening a connection.
                hgl_ai_kit::service::scm::dispatch(|stop| {
                    run_tester(settings::process_path()?, || Ok(service_stop(stop.recv())))
                        .map(drop)
                })?;
                return Ok(Done::new(Value::Null, ""));
            }
            ensure!(args.is_empty(), "unexpected arguments");
            return run_tester(ctx.host_file()?, stops);
        }
        tokio::runtime::Runtime::new()?.block_on(async {
            // In a turn this is the turn's relay, and no setting is read.
            let hub =
                command::hub(ctx, || Ok(settings::load_from(&ctx.host_file()?, "hub")?)).await?;
            client(hub.as_ref(), cmd, args, ctx.request.clone()).await
        })
    }
}

fn run_tester<S: Stream<Item = ()> + Unpin>(
    path: std::path::PathBuf,
    stops: impl FnOnce() -> Result<S>,
) -> Result<Done> {
    // Before all waits: a roll can replace the file meanwhile.
    let program = crate::exec::own::running().context("cannot open the tester's own program")?;
    tokio::runtime::Runtime::new()?.block_on(async {
        let config: HubSettings = settings::load_from(&path, "hub")?;
        let credential = config.credential_path()?;
        let hub = NatsHub::connect(&config.url, &credential, Arc::new(UtcClock)).await?;
        let mut cfg: Settings = settings::load_from(&path, "tester")?;
        cfg.host_file = Some(path);
        progress();
        serve(Arc::new(hub), program, cfg, stops()?).await
    })
}

/// Only the console has a second signal that can cut a drain short.
#[cfg(any(windows, test))]
pub(crate) fn service_stop(stop: impl Future<Output = ()>) -> impl Stream<Item = ()> + Unpin {
    Box::pin(stream::once(stop))
}

fn progress() {
    #[cfg(windows)]
    if let Err(error) = hgl_ai_kit::service::scm::progress() {
        tracing::warn!(%error, "cannot report tester progress to SCM");
    }
}

fn display(value: Value) -> Result<Done> {
    let text = serde_json::to_string_pretty(&value)?;
    Ok(Done::new(value, text))
}
#[cfg(windows)]
fn stops() -> Result<impl Stream<Item = ()> + Unpin> {
    let mut interrupt = tokio::signal::windows::ctrl_c()?;
    let mut handover = tokio::signal::windows::ctrl_break()?;
    Ok(stream::poll_fn(move |cx| {
        if interrupt.poll_recv(cx).is_ready() || handover.poll_recv(cx).is_ready() {
            Poll::Ready(Some(()))
        } else {
            Poll::Pending
        }
    }))
}
#[cfg(unix)]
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
/// finish. The second one ends them. While another tester has the work,
/// this one is a standby. `program` is what this process runs.
pub(crate) async fn serve(
    h: Arc<dyn Hub>,
    program: std::fs::File,
    cfg: Settings,
    stops: impl Stream<Item = ()> + Unpin,
) -> Result<Done> {
    serve_lane(h, cfg, stops, |cfg| Lane::of_service(cfg, program)).await
}
/// `serve`, with the lane that `lane` makes of the settings once the locks were tried.
pub async fn serve_lane(
    h: Arc<dyn Hub>,
    cfg: Settings,
    mut stops: impl Stream<Item = ()> + Unpin,
    lane: impl FnOnce(Settings) -> Result<Lane>,
) -> Result<Done> {
    let contracts = Contracts::built().map_err(anyhow::Error::msg)?;
    #[cfg(windows)]
    let _root = hgl_ai_kit::windows::Directory::open(&cfg.root, true)?;
    #[cfg(unix)]
    std::fs::create_dir_all(&cfg.root)?;
    let (mut locks, mut lock) = Locks::new(&cfg.root)?;
    let host = cfg.host.clone();
    let worker = Worker::new(lane(cfg)?);
    // One that is free is no use yet beside runs that this tester cannot leave alone.
    let mut standby = lock.is_none() || !worker.can_begin().context("runs of an earlier tester")?;
    let served: Result<()> = async {
        let (open, live) = if !standby {
            // A start waits for a cap that an earlier process left.
            if !begin_unless_stopped(&worker, &h, next_stop(&mut stops)).await? {
                return Ok(());
            }
            (None, None)
        } else {
            worker.check_identity(h.as_ref())?;
            tracing::info!("standby: another tester has the work, or runs that go on");
            let (open, live) = tokio::sync::watch::channel(false);
            (Some(open), Some(live))
        };
        progress();
        let host_file = worker
            .lane
            .cfg
            .host_file
            .clone()
            .unwrap_or_else(|| worker.lane.cfg.root.join("host.toml"));
        let mut service = Tester::service(h.clone())
            .boot(way::boot().context("cannot read boot")?, Some(&host))
            .host_file(&host_file);
        if let Some(live) = live {
            service = service.standby(live);
        }
        // The kit reads the id itself only where the unit gives no boot.
        if let Some(id) = way::boot_id() {
            service = service.boot_id(&id);
        }
        // Recovery can already be fetching while the kit opens its streams.
        // Before start returns there is no runner to stop.
        let mut running = tokio::select! {
            biased;
            Some(()) = stops.next() => {
                worker.quiesce();
                drain(&worker, h.as_ref(), &mut lock, next_stop(&mut stops)).await;
                return Ok(());
            }
            up = service.start(Tester::new(contracts, worker.clone())) => up?,
        };
        if let Some(open) = open {
            let begun = tokio::select! {
                biased;
                _ = running.wait(|_| false) => return Ok(running.join().await?),
                begun = take_over(&worker, &h, &mut stops, &mut lock, locks.wait()) => begun,
            };
            match begun {
                Ok(true) => {
                    standby = false;
                    open.send_replace(true);
                }
                Ok(false) => return Ok(running.stop().await?),
                Err(error) => {
                    let _ = running.stop().await;
                    return Err(error);
                }
            }
        }
        tokio::select! {
            biased;
            Some(()) = stops.next() => finish(&worker, h.as_ref(), &mut lock, running, &mut stops).await?,
            _ = running.wait(|_| false) => running.join().await?,
        }
        Ok(())
    }
    .await;
    // Where the work was not handed over, keep it until any that was dispatched before the
    // error has ended, including takeover and scratch cleanup from an interrupted start.
    worker.shutdown().await;
    drop(lock);
    drop(locks);
    if standby {
        use futures::FutureExt;
        // Never wait for a second hub read on exit. An uncleared lease expires.
        let clear = resources::standby(h.as_ref(), &worker.lane, false);
        if let Some(Err(e)) = clear.now_or_never() {
            tracing::warn!(%e, "could not clear standby");
        }
    }
    progress();
    served?;
    display(json!({"stopped":true}))
}

/// Who may work in a root. A tester holds `tester.lock` to its end, shared with the others,
/// and the one that takes work holds `tester.work` too. It gives that up while its last runs
/// go on (hgl-ai#7288). A tester from before that needs `tester.lock` alone. So it waits
/// until no other one is left, however those end, and cannot take their runs for dead ones.
#[cfg(unix)]
struct Locks {
    root: std::path::PathBuf,
    shared: Option<crate::lock::FileLock>,
}

#[cfg(unix)]
impl Locks {
    /// The lock of the work comes too where both are free.
    fn new(
        root: &std::path::Path,
    ) -> std::io::Result<(Self, Option<hgl_ai_kit::standby::FileLock>)> {
        let shared = crate::lock::FileLock::try_shared(&root.join("tester.lock"))?;
        let work = match shared {
            Some(_) => hgl_ai_kit::standby::FileLock::try_lock(&root.join("tester.work"))?,
            None => None,
        };
        let root = root.to_owned();
        Ok((Self { root, shared }, work))
    }
    async fn wait(&mut self) -> std::io::Result<hgl_ai_kit::standby::FileLock> {
        if self.shared.is_none() {
            let path = self.root.join("tester.lock");
            self.shared = Some(crate::lock::FileLock::wait_shared(path).await?);
        }
        hgl_ai_kit::standby::FileLock::wait(self.root.join("tester.work")).await
    }
}

/// On Windows the work is never given up before the end, so one post lock does.
#[cfg(windows)]
struct Locks {
    root: std::path::PathBuf,
    waiting: Option<hgl_ai_kit::standby::Waiting>,
}

#[cfg(windows)]
impl Locks {
    fn new(
        root: &std::path::Path,
    ) -> std::io::Result<(Self, Option<hgl_ai_kit::standby::FileLock>)> {
        let (waiting, work) = match hgl_ai_kit::standby::post(root, "tester")? {
            hgl_ai_kit::standby::Post::Serving(work) => (None, Some(work)),
            hgl_ai_kit::standby::Post::Standby(waiting) => (Some(waiting), None),
        };
        Ok((
            Self {
                root: root.to_owned(),
                waiting,
            },
            work,
        ))
    }
    async fn wait(&mut self) -> std::io::Result<hgl_ai_kit::standby::FileLock> {
        match self.waiting.take() {
            Some(waiting) => waiting.taken().await,
            None => hgl_ai_kit::standby::FileLock::wait(self.root.join("tester.lock")).await,
        }
    }
}

/// A stop can arrive inside the poll that returns the lock or finishes
/// recovery. Recheck after each, before writing figures or opening dispatch.
pub(crate) async fn take_over<L>(
    worker: &Worker,
    h: &Arc<dyn Hub>,
    stops: &mut (impl Stream<Item = ()> + Unpin),
    lock: &mut Option<L>,
    grant: impl Future<Output = std::io::Result<L>>,
) -> Result<bool> {
    let stop = next_stop(stops);
    tokio::pin!(stop);
    // It is held already where only runs of an earlier tester are in the way.
    if lock.is_none() {
        tokio::select! {
            biased;
            () = &mut stop => return Ok(false),
            guard = grant => *lock = Some(guard?),
            () = resources::waiting(h.as_ref(), &worker.lane) => unreachable!(),
        }
    }
    tokio::select! {
        biased;
        () = &mut stop => return Ok(false),
        () = worker.fit(h.as_ref()) => {}
        () = resources::waiting(h.as_ref(), &worker.lane) => unreachable!(),
    }
    tokio::select! {
        biased;
        () = &mut stop => return Ok(false),
        cleared = resources::standby(h.as_ref(), &worker.lane, false) => {
            if let Err(e) = cleared {
                tracing::warn!(%e, "could not clear standby");
            }
        }
    }
    let active = begin_unless_stopped(worker, h, stop).await?;
    if active {
        tracing::info!("the other tester has let go: taking work");
    }
    Ok(active)
}

pub(crate) async fn begin_unless_stopped(
    worker: &Worker,
    h: &Arc<dyn Hub>,
    stop: impl Future<Output = ()>,
) -> Result<bool> {
    use futures::FutureExt;
    tokio::pin!(stop);
    let activate = tokio::select! {
        biased;
        () = &mut stop => return Ok(false),
        ready = prepare(worker, h) => ready?,
    };
    if stop.now_or_never().is_some() {
        return Ok(false);
    }
    activate();
    Ok(true)
}

#[cfg(test)]
pub(crate) async fn begin(worker: &Worker, h: &Arc<dyn Hub>) -> Result<()> {
    begin_unless_stopped(worker, h, std::future::pending()).await?;
    Ok(())
}

/// Take work, with its lock held. The step figures come first, however long the hub
/// takes to give them, so that no queued run starts under those of the host file alone.
async fn prepare<'a>(worker: &'a Worker, h: &Arc<dyn Hub>) -> Result<impl FnOnce() + 'a> {
    // Before the host's row is written, which may be another host's.
    worker.check_identity(h.as_ref())?;
    worker.follow_figures(h.clone()).await;
    worker.prepare(h.clone()).await
}
/// Take no more messages and begin no more runs, and wait for those that run.
async fn finish(
    worker: &Worker,
    h: &dyn Hub,
    lock: &mut Option<hgl_ai_kit::standby::FileLock>,
    running: Running,
    stops: &mut (impl Stream<Item = ()> + Unpin),
) -> Result<()> {
    worker.quiesce();
    tracing::info!("stopping: no new test starts, a second signal ends those that run");
    let again = next_stop(stops);
    tokio::pin!(again);
    let Some(stopped) = running.stop_unless(&mut again).await else {
        return Ok(());
    };
    progress();
    // Say so now: the exit waits for the runs.
    if let Err(error) = &stopped {
        tracing::error!(%error, "the service failed as it stopped");
    }
    drain(worker, h, lock, again).await;
    Ok(stopped?)
}

/// Wait for the runs. `lock`, which is of the work, goes to a tester that waits for it as
/// soon as only runs past their preparation are left, which that one leaves alone.
async fn drain(
    worker: &Worker,
    h: &dyn Hub,
    lock: &mut Option<hgl_ai_kit::standby::FileLock>,
    again: impl Future<Output = ()>,
) {
    const FORCED: &str = "stopped again: ending what still runs";
    let left = worker.at_work();
    if !left.is_empty() {
        tracing::info!(runs = %left.join(" "), "the exit waits for these");
    }
    tokio::pin!(again);
    tokio::select! {
        biased;
        () = worker.drained() => return,
        () = &mut again => return tracing::warn!("{FORCED}"),
        () = worker.can_hand_over(h) => {}
    }
    // Once begun this is not cut short: the lock must not go before it.
    let handing = worker.hand_over();
    tokio::pin!(handing);
    let forced = tokio::select! {
        biased;
        () = &mut handing => false,
        () = &mut again => {
            tracing::warn!("{FORCED}");
            worker.cancel_runs();
            handing.await;
            true
        }
    };
    drop(lock.take());
    tracing::info!("another tester can take work now");
    if forced {
        return;
    }
    tokio::select! {
        biased;
        () = async {
            worker.drained().await;
            worker.finishing_done().await;
        } => {}
        () = again => tracing::warn!("{FORCED}"),
    }
}

async fn next_stop(stops: &mut (impl Stream<Item = ()> + Unpin)) {
    if stops.next().await.is_none() {
        std::future::pending().await
    }
}

#[tokio::test(start_paused = true)]
async fn only_a_second_console_signal_can_force_a_stop() {
    use futures::FutureExt;

    let stop = tokio::sync::Notify::new();
    let mut service = service_stop(stop.notified());
    assert!(futures::poll!(service.next()).is_pending());
    stop.notify_one();
    assert_eq!(service.next().await, Some(()));
    stop.notify_one();
    assert!(next_stop(&mut service).now_or_never().is_none());

    let mut console = stream::iter([(), ()]);
    assert_eq!(console.next().await, Some(()));
    assert!(next_stop(&mut console).now_or_never().is_some());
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
    let mut run = h.doc_get(&format!("doc.tester.run.{id}")).await?;
    if run.is_none() && body["way"] == "end" {
        run = h.doc_get(&format!("doc.tester.program-host.{id}")).await?;
    }
    let Some(run) = run.map(|d| d.value) else {
        return Ok(None);
    };
    let host = run["host"].as_str().context("run names no host")?;
    ensure!(hgl_ai_kit::hub::is_host(host), "run names no valid host");
    Ok(Some(host.to_owned()))
}
fn usage(why: impl Into<String>) -> anyhow::Error {
    command::Usage(why.into()).into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PlatformFilter {
    platform: Platform,
    arch: Option<&'static str>,
}

impl PlatformFilter {
    fn parse(value: &str) -> Result<Self> {
        let (os, arch) = match value.split_once('-') {
            Some((os, arch)) => (os, Some(arch)),
            None => (value, None),
        };
        let bad = || {
            usage(format!(
                "invalid --platform {value:?}: expected linux, macos, windows, or <os>-<arch>"
            ))
        };
        let Ok(platform) = os.parse::<Platform>() else {
            return Err(bad());
        };
        let arch = match arch {
            None => None,
            Some("x86_64") => Some("x86_64"),
            Some("aarch64" | "arm64") => Some("aarch64"),
            Some(_) => return Err(bad()),
        };
        Ok(Self { platform, arch })
    }

    fn matches(self, row: &Value) -> bool {
        row["platform"].as_str() == Some(self.platform.as_str())
            && self.arch.is_none_or(|a| row["arch"].as_str() == Some(a))
    }
}

fn parse_status(value: &str) -> Result<crate::build::BuildStatus> {
    use crate::build::BuildStatus;
    match value {
        "queued" => Ok(BuildStatus::Queued),
        "paused" => Ok(BuildStatus::Paused),
        "running" => Ok(BuildStatus::Running),
        "pass" => Ok(BuildStatus::Pass),
        "fail" => Ok(BuildStatus::Fail),
        "not-run" => Ok(BuildStatus::NotRun),
        "stopped" => Ok(BuildStatus::Stopped),
        "skipped" => Ok(BuildStatus::Skipped),
        _ => Err(usage(format!(
            "invalid --status {value:?}: expected queued, paused, running, pass, fail, \
             not-run, stopped, or skipped"
        ))),
    }
}

/// The purposes that the run document allows.
const PURPOSES: [&str; 8] = [
    "iterate", "ready", "gate", "custom", "release", "artifact", "nightly", "main",
];

fn next_value<'a>(
    flag: &str,
    inline: Option<&'a str>,
    iter: &mut std::slice::Iter<'a, String>,
) -> Result<&'a str> {
    if let Some(value) = inline {
        return Ok(value);
    }
    match iter.next().map(String::as_str) {
        Some(value) if !value.starts_with('-') => Ok(value),
        _ => Err(usage(format!("{flag} needs a value"))),
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ListFilter<'a> {
    unit: Option<&'a str>,
    repo: Option<&'a str>,
    status: Option<crate::build::BuildStatus>,
    platform: Option<PlatformFilter>,
    host: Option<&'a str>,
    purpose: Option<&'a str>,
    limit: Option<usize>,
}

fn parse_list_args(args: &[String]) -> Result<ListFilter<'_>> {
    let mut filter = ListFilter::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if !arg.starts_with('-') {
            if filter.unit.is_some() {
                return Err(usage(format!("unexpected argument {arg:?}")));
            }
            filter.unit = Some(arg.as_str());
            continue;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(f, v)| (f, Some(v)));
        match flag {
            "--repo" => {
                if filter.repo.is_some() {
                    return Err(usage("duplicate --repo"));
                }
                let value = next_value(flag, inline, &mut iter)?;
                if check_repo(value).is_err() {
                    return Err(usage(format!("invalid --repo {value:?}")));
                }
                filter.repo = Some(value);
            }
            "--status" => {
                if filter.status.is_some() {
                    return Err(usage("duplicate --status"));
                }
                let value = next_value(flag, inline, &mut iter)?;
                filter.status = Some(parse_status(value)?);
            }
            "--platform" => {
                if filter.platform.is_some() {
                    return Err(usage("duplicate --platform"));
                }
                let value = next_value(flag, inline, &mut iter)?;
                filter.platform = Some(PlatformFilter::parse(value)?);
            }
            "--host" => {
                if filter.host.is_some() {
                    return Err(usage("duplicate --host"));
                }
                let value = next_value(flag, inline, &mut iter)?;
                if !hgl_ai_kit::hub::is_host(value) {
                    return Err(usage(format!("invalid --host {value:?}")));
                }
                filter.host = Some(value);
            }
            "--purpose" => {
                if filter.purpose.is_some() {
                    return Err(usage("duplicate --purpose"));
                }
                let value = next_value(flag, inline, &mut iter)?;
                if !PURPOSES.contains(&value) {
                    return Err(usage(format!(
                        "invalid --purpose {value:?}: expected one of {}",
                        PURPOSES.join(", ")
                    )));
                }
                filter.purpose = Some(value);
            }
            "--limit" => {
                if filter.limit.is_some() {
                    return Err(usage("duplicate --limit"));
                }
                let value = next_value(flag, inline, &mut iter)?;
                let Ok(n) = value.parse::<usize>() else {
                    return Err(usage(format!("invalid --limit {value:?}")));
                };
                if n == 0 {
                    return Err(usage("--limit must be at least 1"));
                }
                filter.limit = Some(n);
            }
            _ => return Err(usage(format!("unknown option {flag:?}"))),
        }
    }
    Ok(filter)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct SpeedFilter<'a> {
    unit: Option<&'a str>,
    platform: Option<PlatformFilter>,
}

fn parse_speed_args(args: &[String]) -> Result<SpeedFilter<'_>> {
    let mut filter = SpeedFilter::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if !arg.starts_with('-') {
            if filter.unit.is_some() {
                return Err(usage(format!("unexpected argument {arg:?}")));
            }
            filter.unit = Some(arg.as_str());
            continue;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(f, v)| (f, Some(v)));
        match flag {
            "--platform" => {
                if filter.platform.is_some() {
                    return Err(usage("duplicate --platform"));
                }
                let value = next_value(flag, inline, &mut iter)?;
                filter.platform = Some(PlatformFilter::parse(value)?);
            }
            _ => return Err(usage(format!("unknown option {flag:?}"))),
        }
    }
    Ok(filter)
}

#[derive(Debug, Default, PartialEq, Eq)]
struct FlakesFilter<'a> {
    unit: Option<&'a str>,
    repo: Option<&'a str>,
    platform: Option<PlatformFilter>,
    step: Option<&'a str>,
    limit: Option<usize>,
}

/// A unit as the run document has it: `^[a-z][a-z0-9-]{0,31}$`.
fn unit_ok(unit: &str) -> bool {
    hgl_ai_kit::hub::is_host(unit) && unit.starts_with(|c: char| c.is_ascii_lowercase())
}

fn parse_flakes_args(args: &[String]) -> Result<FlakesFilter<'_>> {
    fn once<T>(slot: &mut Option<T>, flag: &str, value: T) -> Result<()> {
        match slot.replace(value) {
            Some(_) => Err(usage(format!("duplicate {flag}"))),
            None => Ok(()),
        }
    }
    let mut filter = FlakesFilter::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        // The unit alone may come without its flag.
        let (flag, inline) = if !arg.starts_with('-') {
            if filter.unit.is_some() {
                return Err(usage(format!("unexpected argument {arg:?}")));
            }
            ("--unit", Some(arg.as_str()))
        } else {
            arg.split_once('=')
                .map_or((arg.as_str(), None), |(f, v)| (f, Some(v)))
        };
        if !["--repo", "--unit", "--platform", "--step", "--limit"].contains(&flag) {
            return Err(usage(format!("unknown option {flag:?}")));
        }
        let value = next_value(flag, inline, &mut iter)?;
        let bad = || usage(format!("invalid {flag} {value:?}"));
        match flag {
            "--repo" => {
                check_repo(value).map_err(|_| bad())?;
                once(&mut filter.repo, flag, value)?;
            }
            "--unit" if unit_ok(value) => once(&mut filter.unit, flag, value)?,
            "--platform" => once(&mut filter.platform, flag, PlatformFilter::parse(value)?)?,
            "--step" if crate::recipe::name_ok(value) => once(&mut filter.step, flag, value)?,
            "--limit" => {
                let n = value.parse::<usize>().map_err(|_| bad())?;
                if n == 0 {
                    return Err(usage("--limit must be at least 1"));
                }
                once(&mut filter.limit, flag, n)?;
            }
            _ => return Err(bad()),
        }
    }
    Ok(filter)
}

fn parse_resources_args(args: &[String]) -> Result<Option<&str>> {
    match args {
        [] => Ok(None),
        [host] if hgl_ai_kit::hub::is_host(host) => Ok(Some(host)),
        _ => Err(usage("resources [HOST]")),
    }
}

#[derive(Debug, Default, Serialize)]
struct StepStats {
    count: usize,
    median_ms: Option<f64>,
    p90_ms: Option<u64>,
    max_ms: Option<u64>,
}

#[derive(Debug, Default, Serialize)]
struct Stats {
    count: usize,
    median_ms: Option<f64>,
    p90_ms: Option<u64>,
    max_ms: Option<u64>,
    hosts: BTreeSet<String>,
    steps: BTreeMap<String, StepStats>,
}

fn timing(times: &mut [u64]) -> StepStats {
    times.sort_unstable();
    let count = times.len();
    StepStats {
        count,
        median_ms: (count > 0)
            .then(|| (times[(count - 1) / 2] as f64 + times[count / 2] as f64) / 2.0),
        // Nearest rank: ceil(0.9 * count), one-based.
        p90_ms: (count > 0).then(|| times[count - count / 10 - 1]),
        max_ms: times.last().copied(),
    }
}

#[derive(Deserialize)]
struct SpeedStep {
    name: String,
    status: StepStatus,
    #[serde(default)]
    wall_ms: Option<u64>,
    #[serde(default)]
    carried_from: Option<String>,
}

#[derive(Deserialize)]
struct SpeedRun {
    host: String,
    #[serde(default)]
    wall_ms: Option<u64>,
    #[serde(default)]
    retry_steps: Option<Value>,
    #[serde(default)]
    steps: Vec<SpeedStep>,
}

fn summarize(runs: &[SpeedRun]) -> Option<Stats> {
    let mut run_times = Vec::new();
    let mut by_step: BTreeMap<&str, Vec<u64>> = BTreeMap::new();
    let mut hosts = BTreeSet::new();
    for run in runs {
        let mut measured = false;
        let full_run =
            run.retry_steps.is_none() && run.steps.iter().all(|s| s.carried_from.is_none());
        if full_run && let Some(ms) = run.wall_ms {
            run_times.push(ms);
            measured = true;
        }
        for step in &run.steps {
            if step.carried_from.is_none()
                && let (StepStatus::Pass, Some(ms)) = (step.status, step.wall_ms)
            {
                by_step.entry(&step.name).or_default().push(ms);
                measured = true;
            }
        }
        if measured && hgl_ai_kit::hub::is_seat(&run.host) {
            hosts.insert(run.host.clone());
        }
    }
    if run_times.is_empty() && by_step.is_empty() {
        return None;
    }
    let overall = timing(&mut run_times);
    let mut steps = BTreeMap::new();
    for (name, mut times) in by_step {
        steps.insert(name.to_owned(), timing(&mut times));
    }
    Some(Stats {
        count: overall.count,
        median_ms: overall.median_ms,
        p90_ms: overall.p90_ms,
        max_ms: overall.max_ms,
        hosts,
        steps,
    })
}

fn speed_key(r: &Value) -> String {
    let repo = r["repo"].as_str().unwrap_or("unknown");
    let unit = r["unit"].as_str().or_else(|| r["kind"].as_str());
    let unit = unit.unwrap_or("unknown");
    let platform = r["platform"].as_str().unwrap_or("unknown");
    match r["arch"].as_str() {
        Some(arch) => format!("{repo}/{unit}/{platform}-{arch}"),
        None => format!("{repo}/{unit}/{platform}"),
    }
}

fn speed_report(rows: &[Value], filter: &SpeedFilter<'_>) -> Result<Value> {
    let mut groups: BTreeMap<String, Vec<SpeedRun>> = BTreeMap::new();
    for r in rows.iter().filter(|r| {
        r["status"] == "pass"
            && r["reused"].is_null()
            && r["replaced"].is_null()
            && r["without"].is_null()
            && filter.unit.is_none_or(|u| r["unit"] == u)
            && filter.platform.is_none_or(|p| p.matches(r))
    }) {
        let run: SpeedRun = serde_json::from_value(r.clone())?;
        groups.entry(speed_key(r)).or_default().push(run);
    }
    let mut report = BTreeMap::new();
    for (k, runs) in &groups {
        if let Some(stats) = summarize(runs) {
            report.insert(k.as_str(), stats);
        }
    }
    Ok(serde_json::to_value(report)?)
}

pub(crate) async fn client(
    h: &dyn Hub,
    cmd: &str,
    args: &[String],
    request: Option<Value>,
) -> Result<Done> {
    match cmd {
        "list" => {
            let filter = parse_list_args(args)?;
            // Keys are ordered by run id. Stop at the newest N matches,
            // then display those in the same order as an unlimited list.
            let mut rows = Vec::new();
            let matches = |r: &Value| {
                filter.unit.is_none_or(|u| r["unit"].as_str() == Some(u))
                    && filter.repo.is_none_or(|v| r["repo"].as_str() == Some(v))
                    && filter.status.is_none_or(|s| r["status"] == s.as_str())
                    && filter.platform.is_none_or(|p| p.matches(r))
                    && filter.host.is_none_or(|v| r["host"] == v)
                    && filter.purpose.is_none_or(|v| r["purpose"] == v)
            };
            for name in h.doc_keys(crate::service::PREFIX).await?.into_iter().rev() {
                if let Some(doc) = h.doc_get(&name).await?
                    && matches(&doc.value)
                {
                    rows.push(doc.value);
                    if Some(rows.len()) == filter.limit {
                        break;
                    }
                }
            }
            rows.reverse();
            let text = crate::render::runs(&rows);
            Ok(Done::new(rows.into(), text))
        }
        "speed" => {
            let filter = parse_speed_args(args)?;
            let rows = records(h).await?;
            display(speed_report(&rows, &filter)?)
        }
        "flakes" => {
            let filter = parse_flakes_args(args)?;
            let mut rows = records(h).await?;
            rows.retain(|r| {
                filter.unit.is_none_or(|u| r["unit"] == u)
                    && filter.repo.is_none_or(|v| r["repo"] == v)
            });
            let mut rates = crate::flakes::rates(rows, h.clock().now(), |r| {
                filter.platform.is_none_or(|p| p.matches(r))
            })?;
            if filter.platform.is_some() || filter.step.is_some() || filter.limit.is_some() {
                rates = crate::flakes::narrow(rates, filter.step, filter.limit);
            }
            let text = crate::render::flakes(&rates);
            Ok(Done::new(serde_json::to_value(rates)?, text))
        }
        // By host: each tester writes its own.
        "resources" => {
            let names = match parse_resources_args(args)? {
                None => h.doc_keys(IN_FORCE).await?,
                Some(host) => vec![format!("{IN_FORCE}{host}")],
            };
            let mut rows = Vec::new();
            for name in names {
                let doc = h.doc_get(&name).await?;
                let mut row = doc.with_context(|| format!("no {name}"))?.value;
                if let Some(host) = name.strip_prefix(IN_FORCE)
                    && let Some(load) = resources::load(h, host).await
                {
                    row["load"] = json!(load);
                }
                if let Some(reason) = resources::handover(h, &mut row).await {
                    row["reason"] = reason.into();
                }
                rows.push(row);
            }
            let text = crate::render::resources(&rows);
            Ok(Done::new(rows.into(), text))
        }
        "status" => {
            let id = args.first().context("status RUN")?;
            check_build_id(id)?;
            let mut r = h
                .doc_get(&format!("doc.tester.run.{id}"))
                .await?
                .context("unknown run")?
                .value;
            if matches!(r["status"].as_str(), Some("queued" | "running"))
                && let Some(host) = r["host"].as_str()
                && let Ok(Some(mut row)) = h.doc_get(&format!("{IN_FORCE}{host}")).await
                && let Some(reason) = resources::handover(h, &mut row.value).await
            {
                if r["status"] == "queued" {
                    r["reason"] = reason.clone().into();
                    r.as_object_mut().unwrap().remove("queue_position");
                }
                r["handover"] = reason.into();
            }
            let mut s: crate::build::Summary = serde_json::from_value(r.clone())?;
            s.wall_ms = s.wall_ms_at(h.clock().now());
            let way = way_out(&r);
            let text = crate::render::status(&r, &s, way.as_deref());
            if let Some(way) = way {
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
            if cmd == "log" {
                let reply = log::request(h, draft).await?;
                return match reply.content {
                    LogContent::Bytes(bytes) => {
                        Ok(Done::new(reply.value, String::from_utf8_lossy(&bytes)))
                    }
                    LogContent::GoneWithTask | LogContent::Other => display(reply.value),
                };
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
        for command in [
            "status RUN",
            "list [UNIT] [--repo REPO] [--status STATUS] [--platform PLATFORM] [--host HOST]",
            "[--purpose PURPOSE] [--limit N]",
            "speed [UNIT] [--platform PLATFORM]",
            "flakes [UNIT] [--repo REPO] [--unit UNIT] [--platform PLATFORM] [--step STEP]",
            "resources [HOST]",
            "log RUN [--step STEP]",
            "again RUN",
            "serve --service",
        ] {
            assert!(done.text.contains(command), "{}", done.text);
        }
    }
}

crate::integration_items!("src_cli.rs");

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

/// hgl-ai#6414: the JSON output is the reply's own value, whatever the text shows.
#[tokio::test]
async fn a_log_shows_its_text_and_keeps_the_reply_as_json() {
    let run = "20261218-181500-6e7f80";
    let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
    hub.only("req.tester.log", &["operator"]);
    let (operator, tester) = (hub.connect("operator"), hub.connect("tester"));
    let mut requests = tester.requests("tester").await.unwrap();
    let args = [run, "--step", "unit", "--bytes", "0-42"].map(String::from);
    let gone = json!({"gone":"with-task","task":{"repo":"demo","issue":12}});
    let shown = serde_json::to_string_pretty(&gone).unwrap();
    for (reply, want) in [
        (Reply::value(json!({"data":"b2sK/w=="})), Ok("ok\n\u{fffd}")),
        (Reply::value(json!({"data":""})), Ok("")),
        (Reply::value(gone), Ok(shown.as_str())),
        (Reply::refused("only this task"), Err("only this task")),
    ] {
        let value = reply.value.clone();
        let answer = async {
            let given = requests.next().await.unwrap().unwrap();
            let m = given.message.clone().unwrap();
            tester.answer(&m, reply.body(&m.env.id)).await.unwrap();
            given.ack().await.unwrap();
            m.body
        };
        let (done, sent) = tokio::join!(client(&operator, "log", &args, None), answer);
        assert_eq!(sent, json!({"id":run,"step":"unit","bytes":"0-42"}));
        match want {
            Ok(text) => {
                let done = done.unwrap();
                assert_eq!((Some(done.value), done.text.as_str()), (value, text));
            }
            Err(why) => assert_eq!(done.unwrap_err().to_string(), why),
        }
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
        tester.doc_create(&name, row.clone()).await.unwrap();
        let args = [id.clone()];
        let shown = client(&tester, "status", &args, None).await.unwrap();
        let state = row["status"].as_str().unwrap().to_uppercase();
        let first = shown.text.lines().next().unwrap();
        assert!(first.starts_with(&format!("test run {id} hgl-ai/builder at ")));
        assert!(first.contains(&format!(" on test-a (linux-x86_64): {state}")));
        // `--json` is the document, and `way_out` where there is one.
        let mut value = shown.value.clone();
        value.as_object_mut().unwrap().remove("way_out");
        assert_eq!(value, row);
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

#[cfg(test)]
mod list_and_speed {
    use super::*;
    use hgl_ai_kit::hub::memory::MemoryHub;

    struct Fixture<'a> {
        id: &'a str,
        repo: &'a str,
        unit: &'a str,
        host: &'a str,
        platform: &'a str,
        arch: &'a str,
        status: &'a str,
        wall_ms: u64,
    }

    fn run_row(f: Fixture<'_>, steps: Value) -> Value {
        json!({
            "v": 1,
            "id": f.id,
            "repo": f.repo,
            "unit": f.unit,
            "host": f.host,
            "platform": f.platform,
            "arch": f.arch,
            "executor": "local",
            "status": f.status,
            "started_at": "20261218T172233Z",
            "ended_at": "20261218T172419Z",
            "wall_ms": f.wall_ms,
            "log_dir": "",
            "steps": steps,
        })
    }

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_owned()).collect()
    }

    #[tokio::test]
    async fn list_filters_and_limit() {
        let (hub, _) = MemoryHub::scripted();
        let tester = hub.connect("tester");
        let rows = [
            run_row(
                Fixture {
                    id: "20261218-100001-000001",
                    repo: "hgl-ai",
                    unit: "builder",
                    host: "test-a",
                    platform: "linux",
                    arch: "x86_64",
                    status: "pass",
                    wall_ms: 1000,
                },
                json!([]),
            ),
            run_row(
                Fixture {
                    id: "20261218-100002-000002",
                    repo: "hgl-ai",
                    unit: "builder",
                    host: "test-a",
                    platform: "linux",
                    arch: "x86_64",
                    status: "fail",
                    wall_ms: 2000,
                },
                json!([]),
            ),
            run_row(
                Fixture {
                    id: "20261218-100003-000003",
                    repo: "hgl-ai",
                    unit: "tester",
                    host: "test-b",
                    platform: "macos",
                    arch: "aarch64",
                    status: "pass",
                    wall_ms: 3000,
                },
                json!([]),
            ),
            run_row(
                Fixture {
                    id: "20261218-100004-000004",
                    repo: "other",
                    unit: "builder",
                    host: "test-a",
                    platform: "windows",
                    arch: "x86_64",
                    status: "not-run",
                    wall_ms: 0,
                },
                json!([]),
            ),
            run_row(
                Fixture {
                    id: "20261218-100005-000005",
                    repo: "hgl-ai",
                    unit: "builder",
                    host: "test-a",
                    platform: "linux",
                    arch: "x86_64",
                    status: "pass",
                    wall_ms: 1500,
                },
                json!([]),
            ),
        ];
        for row in rows {
            let name = format!("doc.tester.run.{}", row["id"].as_str().unwrap());
            tester.doc_create(&name, row).await.unwrap();
        }
        let list = async |args: &[&str]| -> Vec<String> {
            let w = words(args);
            let done = client(&tester, "list", &w, None).await.unwrap();
            done.value
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["id"].as_str().unwrap().to_owned())
                .collect()
        };

        assert_eq!(
            list(&[]).await,
            [
                "20261218-100001-000001",
                "20261218-100002-000002",
                "20261218-100003-000003",
                "20261218-100004-000004",
                "20261218-100005-000005",
            ]
        );
        assert_eq!(
            list(&["builder"]).await,
            [
                "20261218-100001-000001",
                "20261218-100002-000002",
                "20261218-100004-000004",
                "20261218-100005-000005",
            ]
        );
        let got = list(&["--repo", "other"]).await;
        assert_eq!(got, ["20261218-100004-000004"]);
        let got = list(&["--status", "fail"]).await;
        assert_eq!(got, ["20261218-100002-000002"]);
        let got = list(&["--platform", "macos"]).await;
        assert_eq!(got, ["20261218-100003-000003"]);
        let got = list(&["--platform", "macos-arm64"]).await;
        assert_eq!(got, ["20261218-100003-000003"]);
        let got = list(&["--platform=macos-aarch64"]).await;
        assert_eq!(got, ["20261218-100003-000003"]);
        // The third newest record must never be read for either limit.
        let cut = crate::cut::Cut::new(Arc::new(hub.connect("tester")));
        let older = "doc.tester.run.20261218-100003-000003";
        cut.fail_next_read(older);
        for args in [
            words(&["--limit", "2"]),
            words(&["--repo", "other", "--limit", "1"]),
        ] {
            let done = client(cut.as_ref(), "list", &args, None).await.unwrap();
            // One key listing and exactly two reads through the last match.
            assert_eq!(
                cut.document_calls
                    .swap(0, std::sync::atomic::Ordering::SeqCst),
                3
            );
            assert_eq!(done.value[0]["id"], "20261218-100004-000004");
        }
        assert!(cut.doc_get(older).await.is_err());
        let got = list(&["--limit", "2"]).await;
        let two = ["20261218-100004-000004", "20261218-100005-000005"];
        assert_eq!(got, two);
        let combined = [
            "--repo=hgl-ai",
            "--status=pass",
            "--platform=linux-x86_64",
            "--limit=1",
            "builder",
        ];
        let got = list(&combined).await;
        assert_eq!(got, ["20261218-100005-000005"]);
    }

    /// Three runs. The last one is a rehearsal, which has no unit and no purpose.
    fn listed() -> [Value; 3] {
        let row = |id, host, status| {
            run_row(
                Fixture {
                    id,
                    repo: "hgl-ai",
                    unit: "builder",
                    host,
                    platform: "linux",
                    arch: "x86_64",
                    status,
                    wall_ms: 1000,
                },
                json!([]),
            )
        };
        let mut rows = [
            row("20261218-100001-000001", "test-a", "pass"),
            row("20261218-100002-000002", "test-b", "fail"),
            row("20261218-100003-000003", "test-b", "not-run"),
        ];
        rows[0]["purpose"] = "gate".into();
        rows[1]["purpose"] = "nightly".into();
        rows[2].as_object_mut().unwrap().remove("unit");
        rows
    }

    #[tokio::test]
    async fn list_is_a_table_narrowed_by_host_and_purpose() {
        let (hub, _) = MemoryHub::scripted();
        let tester = hub.connect("tester");
        let rows = listed();
        for row in &rows {
            let name = format!("doc.tester.run.{}", row["id"].as_str().unwrap());
            tester.doc_create(&name, row.clone()).await.unwrap();
        }
        let lines = [
            "20261218-100001-000001 pass hgl-ai builder linux test-a gate 20261218T172233Z",
            "20261218-100002-000002 fail hgl-ai builder linux test-b nightly 20261218T172233Z",
            "20261218-100003-000003 not-run hgl-ai - linux test-b - 20261218T172233Z",
        ];
        let cases: [(&[&str], &[usize]); 7] = [
            (&[], &[0, 1, 2]),
            (&["--host", "test-b"], &[1, 2]),
            (&["--host=test-a"], &[0]),
            (&["--purpose", "gate"], &[0]),
            (&["--purpose=nightly", "--host=test-b", "builder"], &[1]),
            // The limit counts the runs that match.
            (&["--host", "test-a", "--limit", "1"], &[0]),
            (&["--host", "test-b", "--limit", "1"], &[2]),
        ];
        for (args, want) in cases {
            let done = client(&tester, "list", &words(args), None).await.unwrap();
            let values: Vec<_> = want.iter().map(|i| rows[*i].clone()).collect();
            assert_eq!(done.value, Value::from(values), "{args:?}");
            let mut shown = done.text.lines().map(|line| {
                let cells: Vec<_> = line.split_whitespace().collect();
                cells.join(" ")
            });
            let head = "ID STATUS REPO UNIT PLATFORM HOST PURPOSE STARTED AT";
            assert_eq!(shown.next().as_deref(), Some(head), "{args:?}");
            let want: Vec<_> = want.iter().map(|i| lines[*i]).collect();
            assert_eq!(shown.collect::<Vec<_>>(), want, "{args:?}");
        }
    }

    #[tokio::test]
    async fn no_listed_run_is_said_and_stays_an_empty_array() {
        let (hub, _) = MemoryHub::scripted();
        let tester = hub.connect("tester");
        let none = (json!([]), "no matching test runs".to_owned());
        let done = client(&tester, "list", &[], None).await.unwrap();
        assert_eq!((done.value, done.text), none);
        for row in listed() {
            let name = format!("doc.tester.run.{}", row["id"].as_str().unwrap());
            tester.doc_create(&name, row).await.unwrap();
        }
        for args in [
            &["--host", "test-c"][..],
            &["--purpose", "ready"],
            &["--host=test-a", "--purpose=nightly"],
        ] {
            let done = client(&tester, "list", &words(args), None).await.unwrap();
            assert_eq!((done.value, done.text), none, "{args:?}");
        }
    }

    #[test]
    fn invalid_list_and_speed_flags_return_usage() {
        let cases: &[&[&str]] = &[
            &["test", "list", "--unknown"],
            &["test", "list", "-x"],
            &["test", "list", "a", "b"],
            &["test", "list", "--repo"],
            &["test", "list", "--repo", "--unknown"],
            &["test", "list", "--repo", "--status"],
            &["test", "list", "--repo", "--status", "pass"],
            &["test", "list", "--repo", "-x"],
            &["test", "list", "--repo", ""],
            &["test", "list", "--repo", ".bad"],
            &["test", "list", "--repo", "a", "--repo", "b"],
            &["test", "list", "--status"],
            &["test", "list", "--status", "bogus"],
            &["test", "list", "--status", "pass", "--status", "fail"],
            &["test", "list", "--platform"],
            &["test", "list", "--platform", "bsd"],
            &["test", "list", "--platform", "linux-ppc"],
            &["test", "list", "--platform", "linux", "--platform", "macos"],
            &["test", "list", "--host"],
            &["test", "list", "--host="],
            &["test", "list", "--host", ""],
            &["test", "list", "--host", "--purpose", "gate"],
            &["test", "list", "--host", "Bad"],
            &["test", "list", "--host", "a", "--host", "b"],
            &["test", "list", "--purpose"],
            &["test", "list", "--purpose="],
            &["test", "list", "--purpose", ""],
            &["test", "list", "--purpose", "--host", "a"],
            &["test", "list", "--purpose", "bogus"],
            &["test", "list", "--purpose", "gate", "--purpose", "ready"],
            &["test", "list", "--limit"],
            &["test", "list", "--limit", "0"],
            &["test", "list", "--limit", "-1"],
            &["test", "list", "--limit", "many"],
            &["test", "list", "--limit", "1", "--limit", "2"],
            &["test", "speed", "--unknown"],
            &["test", "speed", "--repo", "hgl-ai"],
            &["test", "speed", "a", "b"],
            &["test", "speed", "--platform"],
            &["test", "speed", "--platform", "--unknown"],
            &["test", "speed", "--platform", "plan9"],
            &[
                "test",
                "speed",
                "--platform",
                "linux",
                "--platform",
                "macos",
            ],
        ];
        for case in cases {
            let args = words(case);
            let mut empty = std::io::empty();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = command::run(&Test, &args, &mut empty, &mut out, &mut err);
            let stderr = String::from_utf8_lossy(&err);
            assert_eq!(code, command::EXIT_USAGE, "{case:?}: {stderr}");
            assert!(out.is_empty(), "{case:?}");
            assert!(!err.is_empty(), "{case:?}");
        }
        let err = parse_list_args(&words(&["--limit", "0"])).unwrap_err();
        assert!(err.is::<command::Usage>(), "{err:?}");
        let err = parse_speed_args(&words(&["--bad"])).unwrap_err();
        assert!(err.is::<command::Usage>(), "{err:?}");
    }

    #[tokio::test]
    async fn speed_summarizes_passed_runs_excludes_non_passing_and_skips() {
        let (hub, _) = MemoryHub::scripted();
        let tester = hub.connect("tester");
        let speed = async |args: &[&str]| -> Value {
            let w = words(args);
            let done = client(&tester, "speed", &w, None).await.unwrap();
            done.value
        };

        // Empty hub produces an empty object.
        assert_eq!(speed(&[]).await, json!({}));

        // Failed, not-run, stopped, reused, and replaced runs are excluded.
        let mut reused = run_row(
            Fixture {
                id: "20261218-090001-000001",
                repo: "hgl-ai",
                unit: "builder",
                host: "test-a",
                platform: "linux",
                arch: "x86_64",
                status: "pass",
                wall_ms: 99999,
            },
            json!([{"name": "unit", "status": "pass", "wall_ms": 99999}]),
        );
        reused["reused"] = json!({
            "from": "20261218-090000-000000",
            "host": "test-a",
            "how": "pass"
        });
        let mut replaced = run_row(
            Fixture {
                id: "20261218-090002-000002",
                repo: "hgl-ai",
                unit: "builder",
                host: "test-a",
                platform: "linux",
                arch: "x86_64",
                status: "pass",
                wall_ms: 88888,
            },
            json!([{"name": "unit", "status": "pass", "wall_ms": 88888}]),
        );
        replaced["replaced"] = json!({"by": "20261218-100001-000001"});
        let excluded = [
            run_row(
                Fixture {
                    id: "20261218-090003-000003",
                    repo: "hgl-ai",
                    unit: "builder",
                    host: "test-a",
                    platform: "linux",
                    arch: "x86_64",
                    status: "fail",
                    wall_ms: 77777,
                },
                json!([{"name": "unit", "status": "pass", "wall_ms": 77777}]),
            ),
            run_row(
                Fixture {
                    id: "20261218-090004-000004",
                    repo: "hgl-ai",
                    unit: "builder",
                    host: "test-a",
                    platform: "linux",
                    arch: "x86_64",
                    status: "not-run",
                    wall_ms: 0,
                },
                json!([]),
            ),
            run_row(
                Fixture {
                    id: "20261218-090005-000005",
                    repo: "hgl-ai",
                    unit: "builder",
                    host: "test-a",
                    platform: "linux",
                    arch: "x86_64",
                    status: "stopped",
                    wall_ms: 55555,
                },
                json!([{"name": "unit", "status": "stopped", "wall_ms": 55555}]),
            ),
            reused,
            replaced,
        ];
        for row in excluded {
            let name = format!("doc.tester.run.{}", row["id"].as_str().unwrap());
            tester.doc_create(&name, row).await.unwrap();
        }
        assert_eq!(speed(&[]).await, json!({}));

        // Ten passed runs on linux-x86_64 across two hosts, with skipped steps.
        for i in 1u64..=10 {
            let host = if i % 2 == 0 { "test-b" } else { "test-a" };
            let integration = if i <= 5 {
                json!({"name": "integration", "status": "pass", "wall_ms": i * 500})
            } else {
                json!({"name": "integration", "status": "skipped", "wall_ms": 0})
            };
            let steps = json!([
                {"name": "unit", "status": "pass", "wall_ms": i * 100},
                integration,
                {"name": "nightly", "status": "skipped", "wall_ms": 0},
            ]);
            let id = format!("20261218-1000{i:02}-0000{i:02}");
            let row = run_row(
                Fixture {
                    id: &id,
                    repo: "hgl-ai",
                    unit: "builder",
                    host,
                    platform: "linux",
                    arch: "x86_64",
                    status: "pass",
                    wall_ms: i * 1000,
                },
                steps,
            );
            let name = format!("doc.tester.run.{id}");
            tester.doc_create(&name, row).await.unwrap();
        }

        // A passed run whose only step was skipped (e.g., path-filtered plan).
        let all_skipped = run_row(
            Fixture {
                id: "20261218-110001-000001",
                repo: "hgl-ai",
                unit: "tester",
                host: "mac-a",
                platform: "macos",
                arch: "aarch64",
                status: "pass",
                wall_ms: 50,
            },
            json!([{"name": "only", "status": "skipped", "wall_ms": 0}]),
        );
        let name = "doc.tester.run.20261218-110001-000001";
        tester.doc_create(name, all_skipped).await.unwrap();

        let report = speed(&[]).await;
        assert_eq!(
            report["hgl-ai/builder/linux-x86_64"],
            json!({
                "count": 10,
                "median_ms": 5500.0,
                "p90_ms": 9000,
                "max_ms": 10000,
                "hosts": ["test-a", "test-b"],
                "steps": {
                    "integration": {
                        "count": 5,
                        "median_ms": 1500.0,
                        "p90_ms": 2500,
                        "max_ms": 2500
                    },
                    "unit": {
                        "count": 10,
                        "median_ms": 550.0,
                        "p90_ms": 900,
                        "max_ms": 1000
                    }
                }
            })
        );
        let steps = &report["hgl-ai/builder/linux-x86_64"]["steps"];
        assert!(steps.get("nightly").is_none());
        assert_eq!(
            report["hgl-ai/tester/macos-aarch64"],
            json!({
                "count": 1,
                "median_ms": 50.0,
                "p90_ms": 50,
                "max_ms": 50,
                "hosts": ["mac-a"],
                "steps": {}
            })
        );

        let by_unit = speed(&["builder"]).await;
        assert_eq!(by_unit.as_object().unwrap().len(), 1);
        assert!(by_unit.get("hgl-ai/builder/linux-x86_64").is_some());

        let by_platform = speed(&["--platform", "macos-arm64"]).await;
        assert_eq!(by_platform.as_object().unwrap().len(), 1);
        assert!(by_platform.get("hgl-ai/tester/macos-aarch64").is_some());

        let none = speed(&["builder", "--platform", "macos"]).await;
        assert_eq!(none, json!({}));
    }

    #[tokio::test]
    async fn speed_ignores_missing_wall_ms_and_keeps_explicit_zero() {
        let (hub, _) = MemoryHub::scripted();
        let tester = hub.connect("tester");
        let speed = async |args: &[&str]| -> Value {
            let w = words(args);
            let done = client(&tester, "speed", &w, None).await.unwrap();
            done.value
        };

        // Valid contract example with neither run wall_ms nor step wall_ms.
        let unmeasured = include_str!(
            "../../../contracts/tester/doc.tester.run.v2.examples/ok/ready-worker.json"
        );
        let unmeasured: Value = serde_json::from_str(unmeasured).unwrap();
        let id = unmeasured["id"].as_str().unwrap();
        let name = format!("doc.tester.run.{id}");
        tester.doc_create(&name, unmeasured).await.unwrap();
        assert_eq!(speed(&[]).await, json!({}));

        // Same group: one run with measured wall_ms but stripped step wall_ms,
        // and one run with measured run and step durations.
        let stripped = run_row(
            Fixture {
                id: "20261220-020300-cd0001",
                repo: "demo",
                unit: "demo",
                host: "test-a",
                platform: "linux",
                arch: "x86_64",
                status: "pass",
                wall_ms: 4000,
            },
            json!([{"name": "unit", "status": "pass"}]),
        );
        let name = "doc.tester.run.20261220-020300-cd0001";
        tester.doc_create(name, stripped).await.unwrap();

        let measured = run_row(
            Fixture {
                id: "20261220-020400-cd0002",
                repo: "demo",
                unit: "demo",
                host: "test-b",
                platform: "linux",
                arch: "x86_64",
                status: "pass",
                wall_ms: 2000,
            },
            json!([{"name": "unit", "status": "pass", "wall_ms": 1500}]),
        );
        let name = "doc.tester.run.20261220-020400-cd0002";
        tester.doc_create(name, measured).await.unwrap();

        // Explicit zero durations are measured and must be counted.
        let zero = run_row(
            Fixture {
                id: "20261220-020500-cd0003",
                repo: "zero",
                unit: "fast",
                host: "test-z",
                platform: "linux",
                arch: "x86_64",
                status: "pass",
                wall_ms: 0,
            },
            json!([{"name": "unit", "status": "pass", "wall_ms": 0}]),
        );
        let name = "doc.tester.run.20261220-020500-cd0003";
        tester.doc_create(name, zero).await.unwrap();

        let report = speed(&[]).await;
        assert_eq!(
            report["demo/demo/linux-x86_64"],
            json!({
                "count": 2,
                "median_ms": 3000.0,
                "p90_ms": 4000,
                "max_ms": 4000,
                "hosts": ["test-a", "test-b"],
                "steps": {
                    "unit": {
                        "count": 1,
                        "median_ms": 1500.0,
                        "p90_ms": 1500,
                        "max_ms": 1500
                    }
                }
            })
        );
        assert_eq!(
            report["zero/fast/linux-x86_64"],
            json!({
                "count": 1,
                "median_ms": 0.0,
                "p90_ms": 0,
                "max_ms": 0,
                "hosts": ["test-z"],
                "steps": {
                    "unit": {
                        "count": 1,
                        "median_ms": 0.0,
                        "p90_ms": 0,
                        "max_ms": 0
                    }
                }
            })
        );
    }

    #[tokio::test]
    async fn speed_ignores_carried_steps_and_partial_retry_run_times() {
        let (hub, _) = MemoryHub::scripted();
        let tester = hub.connect("tester");
        let speed = async |args: &[&str]| -> Value {
            let w = words(args);
            let done = client(&tester, "speed", &w, None).await.unwrap();
            done.value
        };

        let full = |id: &'static str| {
            run_row(
                Fixture {
                    id,
                    repo: "demo",
                    unit: "demo",
                    host: "test-a",
                    platform: "linux",
                    arch: "x86_64",
                    status: "pass",
                    wall_ms: 65_000,
                },
                json!([
                    {"name": "heavy", "status": "pass", "wall_ms": 60_000},
                    {"name": "quick", "status": "pass", "wall_ms": 5_000},
                ]),
            )
        };
        let partial = |id: &'static str, unit: &'static str, host: &'static str, steps: Value| {
            let mut row = run_row(
                Fixture {
                    id,
                    repo: "demo",
                    unit,
                    host,
                    platform: "linux",
                    arch: "x86_64",
                    status: "pass",
                    wall_ms: 5_000,
                },
                steps,
            );
            row["retry_steps"] = json!(["quick"]);
            row
        };
        let rows = [
            full("20261220-030100-aa0001"),
            full("20261220-030200-aa0002"),
            partial(
                "20261220-030300-aa0003",
                "demo",
                "test-b",
                json!([
                    {"name": "heavy", "status": "pass", "wall_ms": 0, "carried_from": "20261220-030100-aa0001"},
                    {"name": "quick", "status": "pass", "wall_ms": 5_000},
                ]),
            ),
            partial(
                "20261220-030400-aa0004",
                "demo",
                "test-b",
                json!([
                    {"name": "heavy", "status": "pass", "wall_ms": 0, "carried_from": "20261220-030200-aa0002"},
                    {"name": "quick", "status": "pass", "wall_ms": 5_000},
                ]),
            ),
            // A unit with only partial retries contributes only its executed steps.
            partial(
                "20261220-030500-aa0005",
                "only-retry",
                "test-c",
                json!([
                    {"name": "heavy", "status": "pass", "wall_ms": 0, "carried_from": "20261220-030100-aa0001"},
                    {"name": "quick", "status": "pass", "wall_ms": 5_000},
                ]),
            ),
            // A partial retry with no executed step timings contributes nothing.
            partial(
                "20261220-030600-aa0006",
                "all-carried",
                "test-d",
                json!([
                    {"name": "heavy", "status": "pass", "wall_ms": 0, "carried_from": "20261220-030100-aa0001"},
                ]),
            ),
        ];
        for row in rows {
            let name = format!("doc.tester.run.{}", row["id"].as_str().unwrap());
            tester.doc_create(&name, row).await.unwrap();
        }

        let report = speed(&[]).await;
        assert_eq!(
            report["demo/demo/linux-x86_64"],
            json!({
                "count": 2,
                "median_ms": 65_000.0,
                "p90_ms": 65_000,
                "max_ms": 65_000,
                "hosts": ["test-a", "test-b"],
                "steps": {
                    "heavy": {
                        "count": 2,
                        "median_ms": 60_000.0,
                        "p90_ms": 60_000,
                        "max_ms": 60_000
                    },
                    "quick": {
                        "count": 4,
                        "median_ms": 5_000.0,
                        "p90_ms": 5_000,
                        "max_ms": 5_000
                    }
                }
            })
        );
        assert_eq!(
            report["demo/only-retry/linux-x86_64"],
            json!({
                "count": 0,
                "median_ms": null,
                "p90_ms": null,
                "max_ms": null,
                "hosts": ["test-c"],
                "steps": {
                    "quick": {
                        "count": 1,
                        "median_ms": 5_000.0,
                        "p90_ms": 5_000,
                        "max_ms": 5_000
                    }
                }
            })
        );
        assert!(report.get("demo/all-carried/linux-x86_64").is_none());
    }
}

#[cfg(test)]
mod flakes_and_resources {
    use super::*;
    use hgl_ai_kit::{
        clock::utc_stamp,
        hub::memory::{MemoryClient, MemoryHub},
    };

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_owned()).collect()
    }

    async fn ask(h: &MemoryClient, cmd: &str, args: &[&str]) -> Done {
        client(h, cmd, &words(args), None).await.unwrap()
    }

    /// Runs of now. A step with `true` was flaky.
    async fn with_runs(h: &MemoryClient) {
        let now = utc_stamp(h.clock().now());
        let runs = [
            (
                "demo",
                "alpha",
                "linux",
                "x86_64",
                json!({"unit":true,"lint":false}),
            ),
            (
                "demo",
                "alpha",
                "linux",
                "x86_64",
                json!({"unit":false,"lint":false}),
            ),
            ("demo", "alpha", "linux", "aarch64", json!({"unit":false})),
            ("demo", "alpha", "macos", "aarch64", json!({"unit":true})),
            (
                "demo",
                "beta",
                "linux",
                "x86_64",
                json!({"unit":true,"lint":false}),
            ),
            ("other", "alpha", "linux", "x86_64", json!({"suite":false})),
        ];
        for (n, (repo, unit, platform, arch, steps)) in runs.into_iter().enumerate() {
            let id = format!("20261218-100000-00000{n}");
            let steps = steps.as_object().unwrap().iter();
            let steps: Vec<_> = steps
                .map(|(name, flaky)| json!({"name":name,"status":"pass","flaky":flaky}))
                .collect();
            let row = json!({
                "v":1,"id":id,"repo":repo,"unit":unit,"host":"test-a","platform":platform,
                "arch":arch,"executor":"local","status":"pass","started_at":now,"ended_at":now,
                "log_dir":"","steps":steps,"flakes":{"percent":50,"min_runs":1}
            });
            let name = format!("doc.tester.run.{id}");
            h.doc_create(&name, row).await.unwrap();
        }
    }

    /// The lines below the table's head, each with one space between its cells.
    fn cells(text: &str) -> Vec<String> {
        let line = |l: &str| l.split_whitespace().collect::<Vec<_>>().join(" ");
        text.lines().skip(1).map(line).collect()
    }

    const ALPHA_MACOS: &str = "demo alpha macos unit 1/1 100.0% move to integration";
    const BETA_UNIT: &str = "demo beta linux unit 1/1 100.0% move to integration";
    const ALPHA_UNIT: &str = "demo alpha linux unit 1/3 33.3%";
    const ALPHA_ARM: &str = "demo alpha linux unit 0/1 0.0%";
    const ALPHA_LINT: &str = "demo alpha linux lint 0/2 0.0%";
    const BETA_LINT: &str = "demo beta linux lint 0/1 0.0%";
    const OTHER: &str = "other alpha linux suite 0/1 0.0%";

    #[tokio::test]
    async fn each_flakes_filter_narrows_the_table_and_the_json() {
        let (hub, _) = MemoryHub::scripted();
        let h = hub.connect("tester");
        with_runs(&h).await;
        let all = [
            ALPHA_MACOS,
            BETA_UNIT,
            ALPHA_UNIT,
            ALPHA_LINT,
            BETA_LINT,
            OTHER,
        ];
        let combined = [
            "alpha",
            "--repo=demo",
            "--platform=linux",
            "--step=unit",
            "--limit=1",
        ];
        let cases: [(&[&str], &[&str]); 9] = [
            (&[], &all),
            (&["beta"], &[BETA_UNIT, BETA_LINT]),
            (&["--unit", "beta"], &[BETA_UNIT, BETA_LINT]),
            (&["--repo", "other"], &[OTHER]),
            (&["--platform", "macos"], &[ALPHA_MACOS]),
            (&["--platform=linux-arm64"], &[ALPHA_ARM]),
            (&["--step", "lint"], &[ALPHA_LINT, BETA_LINT]),
            (&["--limit", "2"], &[ALPHA_MACOS, BETA_UNIT]),
            (&combined, &[ALPHA_UNIT]),
        ];
        for (args, want) in cases {
            let done = ask(&h, "flakes", args).await;
            assert_eq!(cells(&done.text), want, "{args:?}");
            let groups = done.value.as_object().unwrap();
            let sizes = groups.values().map(|g| g.as_array().unwrap().len());
            let sizes: Vec<_> = sizes.collect();
            assert_eq!(sizes.iter().sum::<usize>(), want.len(), "{args:?}");
            assert!(!sizes.contains(&0), "{args:?}: {}", done.value);
        }
        let done = ask(&h, "flakes", &[]).await;
        let head = "REPO   UNIT   PLATFORM  STEP   FLAKES/RUNS  7-DAY RATE";
        assert_eq!(done.text.lines().next(), Some(head));
        let first = ask(&h, "flakes", &["--limit", "1"]).await;
        assert_eq!(
            first.value,
            json!({"demo/alpha":[{"repo":"demo","platform":"macos","step":"unit","flakes":1,
                "runs":1,"move_to_integration":true}]})
        );
    }

    #[tokio::test]
    async fn no_flakes_is_said_and_stays_an_empty_object() {
        let (hub, _) = MemoryHub::scripted();
        let h = hub.connect("tester");
        let none = "no matching test ran in the last 7 days";
        let done = ask(&h, "flakes", &[]).await;
        assert_eq!((done.value, done.text.as_str()), (json!({}), none));
        with_runs(&h).await;
        for arg in ["--platform=windows", "--step=none", "--unit=none"] {
            let done = ask(&h, "flakes", &[arg]).await;
            assert_eq!((done.value, done.text.as_str()), (json!({}), none), "{arg}");
        }
    }

    #[test]
    fn invalid_flakes_and_resources_arguments_return_usage() {
        for case in [
            "flakes --unknown",
            "flakes --status pass",
            "flakes -x",
            "flakes a b",
            "flakes a --unit b",
            "flakes --unit a b",
            "flakes Bad",
            "flakes --unit",
            "flakes --unit=",
            "flakes --unit 1a",
            "flakes --repo",
            "flakes --repo --step",
            "flakes --repo .bad",
            "flakes --repo a --repo b",
            "flakes --platform bsd",
            "flakes --platform linux --platform macos",
            "flakes --step No",
            "flakes --step a --step b",
            "flakes --limit 0",
            "flakes --limit -1",
            "flakes --limit many",
            "flakes --limit 1 --limit 2",
            "resources --unknown",
            "resources Bad",
            "resources a b",
        ] {
            let args: Vec<_> = std::iter::once("test").chain(case.split(' ')).collect();
            let args = words(&args);
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = command::run(&Test, &args, &mut std::io::empty(), &mut out, &mut err);
            let stderr = String::from_utf8_lossy(&err);
            assert_eq!(code, command::EXIT_USAGE, "{case}: {stderr}");
            assert!(out.is_empty(), "{case}");
        }
    }

    #[tokio::test]
    async fn resources_are_a_table_with_what_was_refused_and_the_rows_in_json() {
        let (hub, _) = MemoryHub::scripted();
        let h = hub.connect("tester");
        let none = ask(&h, "resources", &[]).await;
        assert_eq!(none.value, json!([]));
        assert_eq!(none.text, "no tester has shown its figures");

        let a = json!({"host":"test-a","in_force":{"figures":{"step_pool_gib":96,
            "step_reserve_gib":24,"step_backfill_seconds":120,"step_jobs":4,"jobs_by_step":{"test":8},
            "step_peak_runs":10,"step_peak_margin_percent":10,"step_peak_margin_mib":256,
            "step_unmeasured_gib":32,"step_poll_ms":1000,"after_failure":"finish-running",
            "after_failure_minutes":5},"pool_bytes":64u64 << 30,
            "since":"20261218T100000Z","rules_revision":3,"set":{"step_jobs":4}},
            "refused":{"rules_revision":5,"error":"too many"},"unknown":[]});
        let b = json!({"host":"test-b","in_force":null,"refused":null,"unknown":["later"]});
        for row in [&a, &b] {
            let name = format!("{IN_FORCE}{}", row["host"].as_str().unwrap());
            h.doc_create(&name, row.clone()).await.unwrap();
        }
        let all = ask(&h, "resources", &[]).await;
        assert_eq!(all.value, json!([a, b]));
        assert!(
            all.text.starts_with("HOST") && all.text.contains("CPUS/STEP"),
            "{}",
            all.text
        );
        let line_a =
            "test-a - - - - - 4 - 64G - - - - finish-running 5 refused rules revision 5: too many";
        let line_b = "test-b - - - - - - - - - - - - - - unknown in the rules: later";
        assert_eq!(cells(&all.text), [line_a, line_b]);
        let one = ask(&h, "resources", &["test-a"]).await;
        assert_eq!(one.value, json!([a]));
        assert_eq!(cells(&one.text), [line_a]);

        let id = "20261218-181500-000001";
        let c = json!({"host":"test-c","used":2,"waiting":3,"running_short":[id],
            "memory":{"reserved_bytes":88u64 << 30,"in_use_bytes":21u64 << 30,
                "growth_bytes":67u64 << 30,"oldest_wait":{"step":"run/suite","seconds":2160},
                "alarm":"a step waits","fix":"lower it"},
            "in_force":{"figures":{"slots":2,"short_slots":1,"short_minutes":6,"step_jobs":8},
            "pool_bytes":null},"refused":null,"unknown":[]});
        h.doc_create(&format!("{IN_FORCE}test-c"), c).await.unwrap();
        let reserved = ask(&h, "resources", &["test-c"]).await;
        let line = format!(
            "test-c 2 2 3 1/1 6 8 - - 88G 21G 67G 36m00s - - ALARM: a step waits; lower it; in extra short slots: {id}"
        );
        assert_eq!(cells(&reserved.text), [line]);
    }
}
