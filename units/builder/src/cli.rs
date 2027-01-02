//! Command front end. A run returns its accepted id. Results arrive on
//! the hub, including the note that starts the next turn.
use crate::service::is_unplaced;
use crate::{
    build::{BuildStatus, Platform, Summary, check_build_id, check_repo, new_build_id},
    lane::{Lane, Settings},
    recipe::unit_ok,
    render::{self, SpeedRow},
    service::{
        Builder, CLAIMS, PREFIX, Worker, by_author, check_identity, claim_doc, follow_waits,
        left::{self, LEFT},
        records,
        resources::IN_FORCE,
        restore_waits, saved_host, stand_in, standby, waits_doc,
    },
    waits::Live,
};
use anyhow::{Context, Result, bail, ensure};
use futures::{Stream, StreamExt, stream};
use hgl_ai_kit::{
    Answer, Draft, HeldDocs, Hub, HubError, Reply, Running, State, UtcClock,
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
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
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
        let runtime = tokio::runtime::Runtime::new()?;
        let left = Arc::new(AtomicBool::new(false));
        let done = runtime.block_on(async {
            if !own_identity {
                // In a turn this is the turn's relay, and no host file is read.
                let hub = hgl_ai_kit::command::hub(ctx, || {
                    Ok(settings::load_from(&ctx.host_file()?, "hub")?)
                })
                .await?;
                if cmd == "run" && args.windows(2).any(|p| p == ["--purpose", "main"]) {
                    ensure!(
                        ctx.request.is_none() && hub.identity() == "operator",
                        "main requires the operator"
                    );
                    let cfg: Settings = settings::load_from(&ctx.host_file()?, "builder")?;
                    return fixed_main(hub.as_ref(), cfg, args).await;
                }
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
                            serve(hub, cfg, stops()?, left.clone()).await
                        }
                    }
                }
            }
        });
        end(runtime, &left);
        done
    }
}
/// The end of a runtime waits for its threads. One that `serve` has `left` may never return,
/// and ends with the process, which until then holds the file of its build.
pub(crate) fn end(runtime: tokio::runtime::Runtime, left: &AtomicBool) {
    if left.load(Ordering::SeqCst) {
        runtime.shutdown_background();
    }
}
const HELP: &str = "\
hgl-ai build COMMAND
run --request FILE                     ask for a build
run --purpose main --repo REPO --head SHA [--unit UNIT]
run --purpose iterate --repo REPO --issue N --head SHA --unit UNIT --steps A,B
                                       TEST only the named build steps
again BUILD                            ask again for a build that did not run
status BUILD                           its record, and the command that gets past its state
status                                 for the operator: the places of finished tasks that
                                       each builder left
left [HOST]                            each of these places, with its size and reason
status --salvage ID                    the recorded tree answer for a tree-remove request
show BUILD                             the same record, including any kept pack
list [UNIT] [--repo REPO] [--status STATUS] [--platform PLATFORM]
     [--host HOST] [--purpose PURPOSE] [--limit N]
                                       the builds; with --limit the N newest, newest first
speed [UNIT] [--repo REPO] [--unit UNIT] [--platform PLATFORM] [--limit N]
                                       times of passed builds alone, and in total from the
                                       ask: what of that total each waited, compiled and
                                       ran; with --limit the N newest
change REPO#N                          each build and test run of a change: what it waited,
                                       compiled and ran, its steps, and a cold or warm tree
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
/// standby. The lock goes as soon as only the builds that run are left. `left` is set if a
/// thread that may never return still writes in a checkout: see [`end`].
pub(crate) async fn serve(
    h: Arc<dyn Hub>,
    cfg: Settings,
    mut stops: impl Stream<Item = ()> + Unpin + Send + 'static,
    left: Arc<AtomicBool>,
) -> Result<Done> {
    #[cfg(test)]
    let before_unlock = cfg
        .script
        .as_ref()
        .and_then(|script| script.before_unlock.lock().unwrap().take());
    let key = format!("doc.builder.control.{}", cfg.host);
    // Its own, so that an old and a new builder on one host each read theirs.
    let contracts = Contracts::built().map_err(anyhow::Error::msg)?;
    // Deploy takes a new version only from an `up` with the boot that its agent read.
    let boot = way::boot().context("cannot read boot")?;
    std::fs::create_dir_all(&cfg.root)?;
    let post = hgl_ai_kit::standby::post(&cfg.root, "builder")?;
    let serving = matches!(post, hgl_ai_kit::standby::Post::Serving(_));
    check_identity(h.as_ref(), &cfg)?;
    let (host, waits) = (cfg.host.clone(), cfg.waits.clone());
    // Before the service starts, which can be given a request to return at once.
    restore_waits(h.as_ref(), &host, &waits).await?;
    if serving {
        // Before `up` goes out, so a handover ordered after this start is not consumed.
        clear_handover(h.as_ref(), &key).await?;
    } else {
        tracing::info!("standby: another builder has builder.lock");
    }
    let (open, live) = tokio::sync::watch::channel(serving);
    let unit = standby::Late::new(serving);
    let host_file = waits
        .file()
        .map(std::path::Path::to_owned)
        .unwrap_or_else(|| cfg.root.join("host.toml"));
    let start = || {
        Builder::service(h.clone())
            .boot(boot, Some(&host))
            .host_file(&host_file)
            .standby(live.clone())
            .start(unit.clone())
    };
    // A standby starts its service at once so it sends `up`, answers health with `standby`,
    // and returns other requests until startup finishes. An ordinary start already holds
    // `builder.lock` and starts its service once `unit.begin` is ready, so it never reports
    // `standby` in health (tree's checkout list already runs in the background, hgl-ai#6569).
    let mut running = if serving { None } else { Some(start().await?) };
    // Nothing of the lane is touched without the lock, not even its connection.
    let clock = h.clock();
    let begun = {
        let begin = async {
            let lock = match post {
                hgl_ai_kit::standby::Post::Serving(lock) => lock,
                hgl_ai_kit::standby::Post::Standby(waiting) => {
                    let lock = waiting.taken().await?;
                    tracing::info!("builder.lock is free: taking work");
                    unit.starting();
                    // The outgoing owner may have published a newer baseline while we waited.
                    restore_waits(h.as_ref(), &host, &waits).await?;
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
    let (lock, lane) = match begun {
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
    // A remote obeys only the newest start, so there the lock stays until the last build ends.
    let local = lane.cfg.remote.is_none();
    let mut lock = Some(lock);
    let worker = Worker::new(lane);
    // From here on a start can run builds, so a stop waits for it and for them.
    let obeying = tokio::spawn(obey(worker.clone(), stops));
    let (mut resources, mut owning) = (None, None);
    // A start that fails ends as any other failure. Its builds are still queued.
    let served: Result<()> = async {
        // First, so that no recovered build starts under the host file's figures alone. To
        // the end of the process, so that a change reaches the steps of a handover too.
        resources = Some(worker.follow_resources(h.clone()).await);
        let started_early = running.is_some();
        let starting = worker.start_with_restored_waits(h.clone());
        tokio::pin!(starting);
        let ownership = if started_early {
            let requests = serve_requests(&worker, h.as_ref(), &mut running, start);
            tokio::pin!(requests);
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
            ownership
        } else {
            owning.insert(starting.await?)
        };
        unit.begin(Builder::new(contracts, worker.clone()));
        if !worker.is_closing() {
            open.send_replace(true);
            if !started_early {
                running = Some(start().await?);
            }
            worker.admit();
        }
        let requests = serve_requests(&worker, h.as_ref(), &mut running, start);
        tokio::pin!(requests);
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
    // A handover or a failure is no signal, and requests can take long to end. A build that
    // needs a place again goes back to the queue from now on.
    worker.close();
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
    worker.finish_tree_overrides().await;
    // After a start that failed the lock stays: it may have left more than its builds.
    if let Some(ownership) = &mut owning
        && local
        && worker.hand_over(h.as_ref(), ownership).await
    {
        #[cfg(test)]
        if let Some((reached, release)) = before_unlock {
            let _ = reached.send(());
            let _ = release.await;
        }
        // Last of all: the next builder starts at once.
        drop(lock.take());
        tracing::info!("builder.lock is free: another builder takes work");
        worker.finish_held(h.as_ref()).await;
    } else {
        tokio::select! {
            biased;
            () = async {
                worker.drained().await;
                worker.programs_ended().await;
            } => {}
            () = worker.ended_running() => {
                // It can be at the end of a build that waits for the hub.
                if let Some(ownership) = &owning {
                    ownership.abort();
                }
                worker.drained().await;
            }
        }
    }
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
    left.store(worker.leaves_writers().await, Ordering::SeqCst);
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
    or end --authors HOST|REPO#N       the same for each queued build that an author asked
                                       for, of that host or that task, one by one
fresh BUILD                            build it again and replace its result
without BUILD STEP                     build a landed artifact again without one step
recipe UNIT [--repo REPO] [--host HOST]  take the unit's recipe from main now
tree-remove PLACE                      save what is not on the forge and remove the place
    or tree-remove --left HOST         the same for each place in `hgl-ai build left HOST`,
                                       one by one; that of an open task stays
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
    let host = claim["host"].as_str().unwrap_or("its host");
    let reason = format!(
        "waits for the builder of {host}, which has not taken it yet; a release first waits \
         for its packages"
    );
    let mut row = json!({"id":id,"purpose":"artifact","status":"queued","host":claim["host"],
        "reason":reason});
    for k in ["repo", "unit", "head", "platform", "arch"] {
        row[k] = claim["asked"]["event"]["body"][k].clone();
    }
    row
}
/// How many claims are looked up at once.
const LOOKUPS: usize = 16;
/// The IDs of the builds and of the claims by a listing of their names. A claim stays when its
/// build has ended, and a listing can lack a build that the hub has. So who meets a claim
/// without a listed build looks that build up, and where there is one goes by [`whole`]
/// (hgl-ai#6659). A listing that lacks claims, or only builds with no claim, is not seen: the
/// kit gives no sign of it (hgl-ai#6663).
struct Listed {
    builds: BTreeSet<String>,
    claims: BTreeSet<String>,
}
async fn listed(h: &dyn Hub) -> Result<Listed> {
    let ids = |names: Vec<String>, of: &str| -> BTreeSet<String> {
        let ids = names.iter().filter_map(|name| name.strip_prefix(of));
        ids.map(str::to_owned).collect()
    };
    let claims = if in_turn(h) {
        BTreeSet::new()
    } else {
        ids(h.doc_keys(CLAIMS).await?, CLAIMS)
    };
    // Second, so that a claim that was just taken has its build here.
    let builds = ids(h.doc_keys(PREFIX).await?, PREFIX);
    Ok(Listed { builds, claims })
}
/// The landed artifacts that no builder has taken yet. No listed build is read.
async fn all_untaken(h: &dyn Hub) -> Result<Vec<Value>> {
    let Listed { builds, claims } = listed(h).await?;
    let mut lookups = stream::iter(claims.difference(&builds))
        .map(|id| async move {
            if h.doc_get(&format!("{PREFIX}{id}")).await?.is_some() {
                return anyhow::Ok((true, None));
            }
            let claim = h.doc_get(&claim_doc(id)).await?;
            Ok((false, claim.map(|claim| untaken(id, &claim.value))))
        })
        .buffered(LOOKUPS);
    let (mut rows, mut ask) = (Vec::new(), true);
    while let Some(looked) = lookups.next().await {
        let (built, row) = looked?;
        if built && ask {
            if let Some((_, untaken)) = whole(h).await? {
                return Ok(untaken);
            }
            ask = false;
        }
        rows.extend(row);
    }
    Ok(rows)
}
/// Every build, and the landed artifacts that no builder has taken yet, each from one read
/// that is whole or an error (hgl-ai#6659). It brings every document, so only what needs
/// them all, or cannot go by a listing, uses it. `None`: the relay of a turn has no such read.
async fn whole(h: &dyn Hub) -> Result<Option<(HeldDocs, Vec<Value>)>> {
    let claims = match h.doc_hold(CLAIMS).await {
        Ok(held) => held.newest().await?,
        Err(HubError::Invalid(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    // Second, so that a claim that was just taken has its build here.
    let builds = h.doc_hold(PREFIX).await?.newest().await?;
    let untaken = claims.iter().filter_map(|(name, claim)| {
        let id = name.strip_prefix(CLAIMS)?;
        let taken = builds.contains_key(&format!("{PREFIX}{id}"));
        (!taken).then(|| untaken(id, &claim.value))
    });
    let untaken = untaken.collect();
    Ok(Some((builds, untaken)))
}
/// Without a held copy: the landed artifacts that are not in `known`, each as its build
/// where it has one.
async fn unlisted(h: &dyn Hub, known: &BTreeSet<String>) -> Result<Vec<Value>> {
    let mut rows = Vec::new();
    for name in h.doc_keys(CLAIMS).await? {
        let Some(id) = name.strip_prefix(CLAIMS).filter(|id| !known.contains(*id)) else {
            continue;
        };
        if let Some(build) = h.doc_get(&format!("{PREFIX}{id}")).await? {
            rows.push(build.value);
        } else if let Some(claim) = h.doc_get(&name).await? {
            rows.push(untaken(id, &claim.value));
        }
    }
    Ok(rows)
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
                        "iterate" | "ready" | "gate" | "custom" | "release" | "artifact" | "main"
                    ) {
                        return Err(bad(
                            "iterate, ready, gate, custom, release, artifact or main",
                        ));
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
    fn matches(&self, row: &Value) -> bool {
        let wanted = [
            ("unit", self.unit.as_deref()),
            ("repo", self.repo.as_deref()),
            ("status", self.status.map(BuildStatus::as_str)),
            ("platform", self.platform.map(Platform::as_str)),
            ("host", self.host.as_deref()),
            ("purpose", self.purpose.as_deref()),
        ];
        wanted
            .iter()
            .all(|(key, want)| want.is_none_or(|want| row[*key] == want))
    }

    /// Those of `rows` that match, without `limit` in the order given.
    fn pick<'a>(&self, rows: impl Iterator<Item = &'a Value>) -> Vec<Value> {
        let mut rows: Vec<_> = rows.filter(|row| self.matches(row)).collect();
        if let Some(limit) = self.limit {
            // An ID starts with the time it was made.
            rows.sort_by(|a, b| b["id"].as_str().cmp(&a["id"].as_str()));
            rows.truncate(limit);
        }
        rows.into_iter().cloned().collect()
    }

    /// The newest that match: no more documents are read than `limit` needs.
    async fn newest(&self, h: &dyn Hub, limit: usize) -> Result<Vec<Value>> {
        let Listed { builds, claims } = listed(h).await?;
        let ids: BTreeSet<_> = builds.union(&claims).collect();
        let mut ask = true;
        let mut rows = Vec::new();
        // The ID starts with the time of the request and is the suffix of both keys.
        for id in ids.into_iter().rev() {
            let build = h.doc_get(&format!("{PREFIX}{id}")).await?;
            if ask && build.is_some() && !builds.contains(id) {
                if let Some((builds, untaken)) = whole(h).await? {
                    let builds = builds.values().map(|doc| &doc.value);
                    return Ok(self.pick(builds.chain(&untaken)));
                }
                ask = false;
            }
            let row = match build {
                Some(doc) => Some(doc.value),
                None if in_turn(h) => None,
                None => {
                    let claim = h.doc_get(&claim_doc(id)).await?;
                    claim.map(|doc| untaken(id, &doc.value))
                }
            };
            if let Some(row) = row.filter(|r| self.matches(r)) {
                rows.push(row);
                if rows.len() == limit {
                    break;
                }
            }
        }
        Ok(rows)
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
    fn eligible(&self, r: &Value) -> bool {
        r["status"] == "pass"
            && r["reused"].is_null()
            && r["replaced"].is_null()
            && r["without"].is_null()
            && self.unit.as_deref().is_none_or(|unit| r["unit"] == unit)
            && self.repo.as_deref().is_none_or(|repo| r["repo"] == repo)
            && self.platform.is_none_or(|platform| platform.matches(r))
    }

    async fn rows(&self, h: &dyn Hub) -> Result<Vec<Value>> {
        let Some(limit) = self.limit else {
            let mut rows = records(h).await?;
            rows.retain(|r| self.eligible(r));
            return Ok(rows);
        };
        // Build IDs begin with their timestamp. Keep reads in that order.
        let mut keys = h.doc_keys(PREFIX).await?;
        keys.sort_unstable();
        let mut reads = stream::iter(keys.into_iter().rev())
            .map(|key| async move { h.doc_get(&key).await })
            .buffered(limit.min(LOOKUPS));
        let mut rows = Vec::new();
        while let Some(doc) = reads.next().await {
            if let Some(doc) = doc?
                && self.eligible(&doc.value)
            {
                rows.push(doc.value);
                if rows.len() == limit {
                    break;
                }
            }
        }
        Ok(rows)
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
/// Guidance for the build `row`, whose builder has the state `control`, and an alternative
/// to use if that builder is gone.
async fn way_out(
    h: &dyn Hub,
    row: &Value,
    control: Option<&str>,
    windows_owner: bool,
) -> Result<Option<(String, Option<String>)>> {
    let (Some(id), Some(status)) = (row["id"].as_str(), row["status"].as_str()) else {
        return Ok(None);
    };
    let over = "hgl-ai build override";
    let way = match status {
        "queued" | "running" => {
            if windows_owner {
                // Windows builders do not handle overrides.
                return Ok(row["host"]
                    .as_str()
                    .filter(|host| !host.is_empty())
                    .map(|host| (format!("contact the Windows builder on {host}"), None)));
            }
            let end = format!("{over} end {id} --reason TEXT");
            let host = row["host"].as_str().unwrap_or_default();
            // A builder that gives no sign of life would not get the request.
            let other = match in_turn(h) {
                true => None,
                false => stand_in(h, host).await?,
            };
            let on = |host: &str| format!("{end} --host {host}");
            if status == "queued"
                && row["reason"]
                    .as_str()
                    .is_some_and(|r| r.starts_with(crate::service::SETTINGS_FAULT))
                && let Some(repo) = crate::service::test_repo(row)
                && !host.is_empty()
            {
                let set =
                    format!("hgl-ai rules set builder.test_slots.{host}.{repo} 1 --reason TEXT");
                return Ok(Some((set, other.map(|other| on(&other.host)))));
            }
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
        // A newer head's build took its place, so `again` is refused.
        "not-run" if crate::service::by_author(row) && row["superseded_by"].is_string() => {
            return Ok(None);
        }
        // `again` and `override fresh` are refused for main batches.
        "pass" | "fail" | "not-run" if row["purpose"] == "main" => {
            let next = "ask for a new main batch".to_owned();
            if status == "not-run" {
                with_settle(row, next)
            } else {
                next
            }
        }
        "pass" | "fail" | "not-run" if windows_owner => "ask for a new build".into(),
        "not-run" => {
            if row["reason"]
                .as_str()
                .is_some_and(|r| r.starts_with(crate::service::SETTINGS_FAULT))
                && let Some(repo) = crate::service::test_repo(row)
                && let Some(host) = row["host"].as_str().filter(|h| !h.is_empty())
            {
                format!(
                    "hgl-ai rules set builder.test_slots.{host}.{repo} 1 --reason TEXT, then \
                     hgl-ai build again {id}"
                )
            } else {
                with_settle(row, format!("hgl-ai build again {id}"))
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
/// Prefix `next` with checkout settlement guidance when the reason names a held command.
fn with_settle(row: &Value, next: String) -> String {
    let mut parts = row["reason"].as_str().unwrap_or_default().split('`');
    match parts.find(|part| part.starts_with(crate::exec::launch::SETTLE)) {
        Some(settle) => {
            format!("make sure that the former command is gone, then {settle}, then {next}")
        }
        None => next,
    }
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
            let row = match way {
                "end" => h.doc_get(&build).await?,
                _ => None,
            };
            // Any builder can end an accepted Ready that has no place yet.
            if row.as_ref().is_some_and(|d| is_unplaced(&d.value)) {
                return Ok(None);
            }
            let unmade = way == "end" && row.is_none();
            let host = if unmade && let Some(claim) = h.doc_get(&claim_doc(id)).await? {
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
/// The left places of `host`, or of each host, as their builders told them last.
async fn left_hosts(h: &dyn Hub, host: Option<&str>) -> Result<Vec<Value>> {
    let mut names = match host {
        Some(host) => {
            ensure!(hgl_ai_kit::hub::is_host(host), "invalid host");
            vec![format!("{LEFT}{host}")]
        }
        None => h.doc_keys(LEFT).await?,
    };
    names.sort();
    let mut rows = Vec::new();
    for name in names {
        let doc = h.doc_get(&name).await?;
        let doc = doc.with_context(|| {
            let host = name.strip_prefix(LEFT).unwrap_or(&name);
            format!("the builder of {host} has told of no left places yet")
        })?;
        rows.push(doc.value);
    }
    Ok(rows)
}
/// Send `draft` and wait for its reply. `Err`: the ID of a request that nobody answered.
async fn ask(h: &dyn Hub, draft: Draft) -> Result<std::result::Result<Reply, String>> {
    let until = h.clock().now() + chrono::Duration::minutes(5);
    Ok(match h.request(draft, until).await? {
        Answer::Reply(m) => Ok(Reply::of(&m.body).context("invalid reply")?.1),
        Answer::NoAnswer { id } => Err(id),
    })
}
/// The operator's alone: a turn's relay gives only the builds.
fn not_in_turn(h: &dyn Hub, what: &str) -> Result<()> {
    ensure!(
        !in_turn(h),
        "{what} is for the operator: a turn's relay does not give the left places"
    );
    Ok(())
}
/// What came of one place of [`remove_left`].
enum Removal {
    /// With the path of the work that tree saved first.
    Removed(Option<String>),
    /// The builder does not let it be asked for by the list, or its task is open by now.
    Stays(String),
    Refused(String),
    /// The builder, or the hub, does not answer: the next one would wait as long.
    Silent(String),
}
/// Ask for the left place `row` of `host` under an ID that names it as listed. The builder
/// judges under its own lock whether the place is still as listed.
async fn remove_one(h: &dyn Hub, host: &str, row: &Value, args: &[String]) -> Result<Removal> {
    let repo = row["repo"]
        .as_str()
        .context("a left place without its repository")?;
    let issue = row["issue"]
        .as_u64()
        .context("a left place without its issue")?;
    let Some(ask_for) = row["ask"].as_str() else {
        let why = row["hold"].as_str().unwrap_or("its builder gives no ID");
        return Ok(Removal::Stays(why.into()));
    };
    if left::task(h, repo, issue).await? == left::Task::Open {
        return Ok(Removal::Stays("its task is open".into()));
    }
    let (body, _) = override_body(args)?;
    let id = left::request_id(h, ask_for, &body).await?;
    let draft = Draft::new("req.builder.override", body).v(3);
    let failed = match ask(h, draft.host(host).id(&id)).await {
        Ok(Ok(reply)) => Ok(reply),
        Ok(Err(_)) => Err("no answer".to_owned()),
        Err(error) => Err(error.to_string()),
    };
    let reply = match failed {
        Ok(reply) => reply,
        // The place can be off the list by the next look, and its request is still there. The
        // kit binds the ID to all that was asked, so each option is told again.
        Err(why) => {
            let [way, place, options @ ..] = args else {
                bail!("no place to remove")
            };
            let id_option = ["--id", id.as_str()];
            let words = [way.as_str(), place.as_str()].into_iter().chain(id_option);
            let words = words.chain(options.iter().map(String::as_str));
            let command = shlex::try_join(words)?;
            return Ok(Removal::Silent(format!(
                "outcome unknown for {id}. Ask for just that again, also once the place is off \
                 the list: hgl-ai build override {command}\n    Where work was saved: hgl-ai \
                 build status --salvage {id}\n    {}",
                render::cut(&why, 200)
            )));
        }
    };
    if reply.state == State::Refused {
        return Ok(Removal::Refused(reply.reason.unwrap_or_default()));
    }
    let journal = h.doc_get(&format!("doc.builder.salvage.{id}")).await?;
    let saved = journal.and_then(|d| d.value["answer"]["salvage"].as_str().map(str::to_owned));
    Ok(Removal::Removed(saved))
}
/// What came of each request of a command that asks for many.
#[derive(Default)]
struct Outcomes {
    rows: Vec<Value>,
    lines: String,
    failed: usize,
}
impl Outcomes {
    /// `done`: nothing is left to do for the `item`, which is of the kind `what`.
    fn add(&mut self, what: &str, item: &str, state: &str, why: Option<String>, done: bool) {
        self.failed += usize::from(!done);
        self.lines.push_str(&format!("{state}  {item}"));
        if let Some(why) = &why {
            // A command to run again is told whole.
            let whole = state == "not known";
            let why = if whole {
                why.clone()
            } else {
                render::cut(why, 400)
            };
            self.lines.push_str(&format!("  {why}"));
        }
        self.lines.push('\n');
        self.rows.push(json!({what:item,"state":state,"why":why}));
    }
    /// `none`: what to say without any. `undone`: what the failed ones are.
    fn finish(self, none: String, undone: &str) -> Result<Done> {
        let Self {
            rows,
            lines,
            failed,
        } = self;
        if rows.is_empty() {
            return Ok(Done::new(rows.into(), none));
        }
        if failed > 0 {
            let error = anyhow::anyhow!("{failed} of {} {undone}", rows.len());
            let failure = hgl_ai_kit::command::WithValue::new(error, rows.into());
            return Err(failure.text(lines).into());
        }
        Ok(Done::new(rows.into(), lines))
    }
}
/// `override tree-remove --left HOST`: [`remove_one`] for each left place of the host, one
/// after the other, and what came of each.
async fn remove_left(h: &dyn Hub, host: &str, rest: &[String]) -> Result<Done> {
    not_in_turn(h, "override tree-remove --left")?;
    let args = |place: &str| {
        let head = ["tree-remove".to_owned(), place.to_owned()];
        head.into_iter()
            .chain(rest.iter().cloned())
            .collect::<Vec<_>>()
    };
    // Before anything is asked: the options are the same for each.
    let (_, asked) = override_body(&args(&format!("{host}=place")))?;
    ensure!(
        asked.id.is_none(),
        "each place is a request of its own: with --id name the PLACE"
    );
    let left = left_hosts(h, Some(host)).await?.remove(0);
    let (mut outcomes, mut silent) = (Outcomes::default(), false);
    for row in left["places"].as_array().into_iter().flatten() {
        let place = row["place"]
            .as_str()
            .context("a left place without its key")?;
        let (state, why) = if silent {
            ("not asked", None)
        } else {
            let removal = remove_one(h, host, row, &args(place)).await;
            match removal.unwrap_or_else(|error| Removal::Silent(error.to_string())) {
                Removal::Removed(saved) => {
                    ("removed", saved.map(|path| format!("work saved in {path}")))
                }
                Removal::Stays(why) => ("stays", Some(why)),
                Removal::Refused(why) => ("refused", Some(why)),
                Removal::Silent(why) => {
                    silent = true;
                    ("not known", Some(why))
                }
            }
        };
        let done = matches!(state, "removed" | "stays");
        outcomes.add("place", place, state, why, done);
    }
    outcomes.finish(
        format!("no left places on {host}\n"),
        "places were not removed",
    )
}
/// `override end --authors OF`: an `end` for each queued build of an author, of the host or the
/// task OF, one after the other, and what came of each.
async fn end_authors(h: &dyn Hub, of: &str, rest: &[String]) -> Result<Done> {
    not_in_turn(h, "override end --authors")?;
    let task = match of.split_once('#') {
        Some((repo, issue)) => {
            check_repo(repo)?;
            Some((repo, issue.parse::<u64>().context("name a task as REPO#N")?))
        }
        None => {
            ensure!(hgl_ai_kit::hub::is_host(of), "name a HOST or a task REPO#N");
            None
        }
    };
    let args = |id: &str| {
        let head = ["end".to_owned(), id.to_owned()];
        head.into_iter()
            .chain(rest.iter().cloned())
            .collect::<Vec<_>>()
    };
    // Before anything is asked: the options are the same for each.
    let (_, asked) = override_body(&args("BUILD"))?;
    ensure!(
        asked.id.is_none() && asked.to.is_none(),
        "each build is a request of its own: with --id or a destination name the BUILD"
    );
    let mut ids: Vec<String> = records(h)
        .await?
        .iter()
        .filter(|r| r["status"] == "queued" && by_author(r))
        .filter(|r| match task {
            Some((repo, issue)) => r["repo"] == repo && crate::lane::task_issue(r) == Some(issue),
            // The host of one that has no place yet only accepted it.
            None => r["host"] == of && !is_unplaced(r),
        })
        .filter_map(|r| r["id"].as_str().map(str::to_owned))
        .collect();
    ids.sort();
    // A builder that gave no answer is not asked again. The others are.
    let (mut outcomes, mut silent) = (Outcomes::default(), BTreeSet::new());
    for id in ids {
        let (body, _) = override_body(&args(&id))?;
        let (state, why) = match override_host(h, &body).await {
            Err(error) => ("not asked", Some(error.to_string())),
            Ok(Some(host)) if silent.contains(&host) => ("not asked", None),
            Ok(host) => {
                let request = override_id(host.as_deref());
                let mut draft = Draft::new("req.builder.override", body).v(3).id(&request);
                if let Some(host) = &host {
                    draft = draft.host(host);
                }
                match ask(h, draft).await {
                    Ok(Ok(reply)) if reply.state == State::Refused => ("refused", reply.reason),
                    Ok(Ok(_)) => ("ended", None),
                    unknown => {
                        // Without a host any builder could have answered.
                        silent.extend(host);
                        let why = match unknown {
                            Err(error) => error.to_string(),
                            _ => unanswered("override", "end", &request, ""),
                        };
                        ("not known", Some(why))
                    }
                }
            }
        };
        outcomes.add("build", &id, state, why, state == "ended");
    }
    outcomes.finish(
        format!("no queued build of an author for {of}\n"),
        "builds were not ended",
    )
}
pub(crate) async fn client(
    h: &dyn Hub,
    cmd: &str,
    args: &[String],
    request: Option<Value>,
) -> Result<Done> {
    if cmd == "override"
        && let [way, flag, rest @ ..] = args
        && way == "tree-remove"
        && flag == "--left"
    {
        let [host, rest @ ..] = rest else {
            bail!("override tree-remove --left HOST --reason TEXT")
        };
        return remove_left(h, host, rest).await;
    }
    if cmd == "override"
        && let [way, flag, rest @ ..] = args
        && way == "end"
        && flag == "--authors"
    {
        let [of, rest @ ..] = rest else {
            bail!("override end --authors HOST|REPO#N --reason TEXT")
        };
        return end_authors(h, of, rest).await;
    }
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
            let mut rows = if let Some(limit) = filter.limit {
                filter.newest(h, limit).await?
            } else if in_turn(h) {
                let mut rows = records(h).await?;
                rows.retain(|row| filter.matches(row));
                rows
            } else if let Some((builds, untaken)) = whole(h).await? {
                let builds = builds.values().map(|doc| &doc.value);
                filter.pick(builds.chain(&untaken))
            } else {
                let mut rows = records(h).await?;
                let known: BTreeSet<_> = rows
                    .iter()
                    .filter_map(|r| r["id"].as_str().map(str::to_owned))
                    .collect();
                rows.extend(unlisted(h, &known).await?);
                rows.retain(|row| filter.matches(row));
                rows
            };
            // `status` has the texts of an artifact's files.
            for row in rows.iter_mut().filter_map(Value::as_object_mut) {
                row.remove("files");
            }
            let text = crate::render::list(&rows);
            Ok(Done::new(rows.into(), text))
        }
        "speed" => {
            let filter = SpeedFilter::parse(args)?;
            let rows = filter.rows(h).await?;
            let mut groups: BTreeMap<String, Vec<(Summary, Split)>> = BTreeMap::new();
            for r in &rows {
                let key = format!(
                    "{}/{}/{}-{}",
                    r["repo"], r["unit"], r["platform"], r["arch"]
                );
                groups
                    .entry(key.replace('"', ""))
                    .or_default()
                    .push((serde_json::from_value(r.clone())?, times::split(r)));
            }
            let report: BTreeMap<&str, Stats> = groups
                .iter()
                .map(|(k, rows)| (k.as_str(), summarize(rows)))
                .collect();
            let table_rows: Vec<_> = report
                .iter()
                .map(|(&group, stats)| SpeedRow {
                    group: group.to_owned(),
                    count: stats.count,
                    median_ms: stats.median_ms,
                    p90_ms: stats.p90_ms,
                    max_ms: stats.max_ms,
                    parts: [
                        &stats.total,
                        &stats.waited,
                        &stats.compiled,
                        &stats.ran,
                        &stats.unknown,
                    ]
                    .map(|part| part.as_ref().map(|p| (p.median_ms, p.p90_ms, p.count))),
                    hosts: stats.hosts.clone(),
                })
                .collect();
            let value = serde_json::to_value(&report)?;
            Ok(Done::new(value, render::speed(&table_rows)))
        }
        "change" => {
            let (repo, number) = times::parse(args)?;
            let report = times::change(h, &repo, number).await?;
            let text = render::change(&report);
            Ok(Done::new(report, text))
        }
        // The step figures in force, by host: each builder writes its own.
        "resources" => {
            let mut names = match args {
                [] => h.doc_keys(IN_FORCE).await?,
                [host] if hgl_ai_kit::hub::is_host(host) => vec![format!("{IN_FORCE}{host}")],
                _ => return Err(Usage("builder resources [HOST]".into()).into()),
            };
            names.sort();
            let untaken = all_untaken(h).await?;
            let mut rows = Vec::new();
            for name in names {
                let doc = h.doc_get(&name).await?;
                let mut row = doc.with_context(|| format!("no {name}"))?.value;
                if let Some(host) = name.strip_prefix(IN_FORCE)
                    && let Some(load) = crate::service::resources::load(h, host).await
                {
                    row["load"] = json!(load);
                }
                // They are in no queue of their builder yet.
                let claimed = untaken.iter().filter(|r| r["host"] == row["host"]).count();
                if claimed > 0 {
                    let waiting = row["waiting"].as_u64().unwrap_or(0);
                    row["waiting"] = json!(waiting + claimed as u64);
                }
                rows.push(row);
            }
            let text = render::resources(&rows);
            Ok(Done::new(rows.into(), text))
        }
        "left" => {
            not_in_turn(h, "build left")?;
            let host = match args {
                [] => None,
                [host] => Some(host.as_str()),
                _ => return Err(Usage("build left [HOST]".into()).into()),
            };
            let rows = left_hosts(h, host).await?;
            let text = render::left(&rows);
            Ok(Done::new(rows.into(), text))
        }
        "status" if args.is_empty() => {
            not_in_turn(h, "build status without a BUILD")?;
            let mut rows = left_hosts(h, None).await?;
            let text = render::left_hosts(&rows);
            for row in rows.iter_mut().filter_map(Value::as_object_mut) {
                row.remove("places");
            }
            Ok(Done::new(rows.into(), text))
        }
        "status" if args.first().is_some_and(|s| s == "--salvage") => {
            let [_, id] = args else {
                bail!("status --salvage ID")
            };
            ensure!(hgl_ai_kit::hub::is_id(id), "invalid request id");
            let doc = h
                .doc_get(&format!("doc.builder.salvage.{id}"))
                .await?
                .with_context(|| format!("no salvage journal for request {id}"))?;
            let plan = doc.value;
            let status = if plan.get("answer").is_some() {
                "removed"
            } else if plan.get("refused").is_some() {
                "refused"
            } else {
                "no recorded answer from tree"
            };
            display(json!({"request":id,"task":plan["key"],"status":status,
                "answer":plan["answer"],"refused":plan["refused"]}))
        }
        "status" | "show" => {
            let id = args.first().with_context(|| format!("{cmd} BUILD"))?;
            check_build_id(id)?;
            let mut control = None;
            let build = h.doc_get(&format!("doc.builder.build.{id}")).await?;
            let (mut row, windows_owner) = match build {
                Some(d) => {
                    let unplaced = is_unplaced(&d.value);
                    let windows_owner = d.value["platform"] == "windows" && !unplaced;
                    // Only a queued build's way out depends on it, and a turn's relay
                    // refuses it: the row's reason names a drain there.
                    if d.value["status"] == "queued"
                        && !windows_owner
                        && !unplaced
                        && !in_turn(h)
                        && let Some(host) = d.value["host"].as_str()
                    {
                        control = h.doc_get(&format!("doc.builder.control.{host}")).await?;
                    }
                    (d.value, windows_owner)
                }
                None if in_turn(h) => bail!("unknown build"),
                None => match h.doc_get(&claim_doc(id)).await? {
                    Some(claim) => (untaken(id, &claim.value), false),
                    None => bail!("unknown build"),
                },
            };
            if is_unplaced(&row) {
                row["reason"] = "it waits for a builder and tester pair".into();
            } else if row["status"] == "queued"
                && !windows_owner
                && !in_turn(h)
                && let Some(repo) = crate::service::test_repo(&row)
                && let Some(host) = row["host"].as_str().filter(|s| !s.is_empty())
                && let Some(res) = h
                    .doc_get(&format!("{}{host}", crate::service::resources::IN_FORCE))
                    .await?
                && let Some(set) = res.value["in_force"]["set"].as_object()
            {
                let configured = set
                    .get("test_slots")
                    .and_then(|m| m.get(repo))
                    .and_then(Value::as_u64)
                    .map(|n| n.min(u32::MAX as u64) as u32);
                if let Some(why) = crate::service::no_test_slot(host, repo, configured) {
                    row.as_object_mut().unwrap().remove("queue_position");
                    row["reason"] = why.into();
                }
            }
            let state = control.as_ref().and_then(|d| d.value["state"].as_str());
            if let Some((way, if_gone)) = way_out(h, &row, state, windows_owner).await? {
                row["way_out"] = way.into();
                if let Some(way) = if_gone {
                    row["way_out_if_builder_gone"] = way.into();
                }
            }
            render::progress_age(&mut row, h.clock().now());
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
            if cmd == "artifact" && b["bytes"].is_string() {
                b["large"] = true.into();
            }
            if cmd == "run" && b["id"].is_null() {
                b["id"] = new_build_id().into();
            }
            if cmd == "run" && b["purpose"] == "iterate" {
                crate::request::named_steps(&b)?;
                if b["worktree_trigger"].is_null() && b["steps"].is_array() {
                    b["worktree_trigger"] = "manual".into();
                }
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
            let log = b["id"]
                .as_str()
                .filter(|_| cmd == "log")
                .map(|id| format!("doc.builder.build.{id}"));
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
            } else if let Some(host) = windows_host(h, cmd, &draft.body).await {
                if let Some(why) = crate::service::alive::windows_away(h, &host).await? {
                    bail!("{why}; nothing was asked");
                }
                draft = draft.host(host);
            }
            if let Some(key) = log {
                use hgl_ai_kit::hub::log::{LogContent, request};
                let log = request(h, draft).await?;
                if let Some(id) = log.value["id"].as_str() {
                    return Ok(Done::new(log.value.clone(), id));
                }
                if let LogContent::Bytes(bytes) = log.content {
                    let mut text = String::from_utf8_lossy(&bytes).into_owned();
                    // The worker relay can allow the log even when the document is private.
                    if let Ok(Some(row)) = h.doc_get(&key).await
                        && row.value["purpose"] == "iterate"
                    {
                        text.insert_str(0, "TEST\n");
                    }
                    return Ok(Done::new(log.value, text));
                }
                return display(log.value);
            }
            let reply = match ask(h, draft).await? {
                Ok(reply) => reply,
                Err(id) => {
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
            display(v)
        }
        _ => bail!("unknown build command"),
    }
}
/// The Windows builder that the request `cmd` with this `body` is for. It takes only what
/// names it (hgl-ai#6400) or, of the reads, what another builder passes on (hgl-ai#6397).
/// A worker's relay takes no host, so what a turn asks stays shared. A record that cannot be
/// read leaves the way to the builders.
async fn windows_host(h: &dyn Hub, cmd: &str, body: &Value) -> Option<String> {
    let named = |v: &Value| {
        let host = v["host"].as_str().filter(|_| v["platform"] == "windows");
        host.map(str::to_owned)
    };
    match cmd {
        _ if in_turn(h) => None,
        "run" => named(body),
        "log" | "artifact" => {
            let owner = crate::service::saved_work(h, body["id"].as_str()?)
                .await
                .ok()?;
            named(&owner.value)
        }
        _ => None,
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
    /// From the ask to the end, which the parts below split. The times above are of the
    /// build alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    total: Option<Part>,
    #[serde(skip_serializing_if = "Option::is_none")]
    waited: Option<Part>,
    #[serde(skip_serializing_if = "Option::is_none")]
    compiled: Option<Part>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ran: Option<Part>,
    #[serde(skip_serializing_if = "Option::is_none")]
    unknown: Option<Part>,
    hosts: BTreeSet<String>,
}
/// The median, the 90th percentile and the longest of `times`, which it sorts.
fn quantiles(times: &mut [u64]) -> Option<(f64, u64, u64)> {
    times.sort_unstable();
    let count = times.len();
    let longest = *times.last()?;
    let median = (times[(count - 1) / 2] as f64 + times[count / 2] as f64) / 2.0;
    // Nearest rank: ceil(0.9 * count), one-based.
    Some((median, times[count - count / 10 - 1], longest))
}
fn summarize(runs: &[(Summary, Split)]) -> Stats {
    let mut walls: Vec<_> = runs.iter().map(|(r, _)| r.wall_ms).collect();
    let all = quantiles(&mut walls);
    let part = |of: fn(&Split) -> Option<u64>| Part::of(runs.iter().map(|(_, split)| of(split)));
    Stats {
        count: runs.len(),
        median_ms: all.map(|(median, ..)| median),
        p90_ms: all.map(|(_, p90, _)| p90),
        max_ms: all.map(|(.., longest)| longest),
        total: part(|s| s.total_ms),
        waited: part(|s| s.waited_ms),
        compiled: part(|s| s.compiled_ms),
        ran: part(|s| s.ran_ms),
        unknown: part(|s| s.unknown_ms),
        hosts: runs
            .iter()
            .map(|(r, _)| &r.host)
            .filter(|h| hgl_ai_kit::hub::is_seat(h))
            .cloned()
            .collect(),
    }
}

mod times;
use times::{Part, Split};

#[cfg(test)]
mod tests;

async fn fixed_main(h: &dyn Hub, cfg: Settings, args: &[String]) -> Result<Done> {
    let mut options = BTreeMap::new();
    for pair in args.chunks(2) {
        ensure!(
            pair.len() == 2
                && matches!(
                    pair[0].as_str(),
                    "--purpose" | "--repo" | "--head" | "--unit"
                )
                && options.insert(pair[0].as_str(), pair[1].as_str()).is_none(),
            "invalid main option {}",
            pair[0]
        );
    }
    ensure!(
        options.get("--purpose") == Some(&"main"),
        "expected --purpose main"
    );
    let repo = *options.get("--repo").context("missing --repo")?;
    let only = options.get("--unit").copied();
    let head = *options.get("--head").context("missing --head")?;
    check_repo(repo)?;
    crate::check_head(head)?;
    let targets = if let Some(unit) =
        only.filter(|u| *u == crate::unit::REPOSITORY || crate::unit::is_area(u))
    {
        cfg.main_pairs(repo, unit)?
            .into_iter()
            .map(|(os, arch)| (unit.into(), os.into(), arch.into()))
            .collect()
    } else {
        let lane = Lane::for_shell(cfg).await?;
        let input = (repo.to_owned(), head.to_owned(), only.map(str::to_owned));
        tokio::task::spawn_blocking(move || lane.fixed_main(&input.0, &input.1, input.2.as_deref()))
            .await??
            .1
    };
    send_main(h, repo, head, targets, only.is_none()).await
}

async fn send_main(
    h: &dyn Hub,
    repo: &str,
    head: &str,
    targets: crate::request::MainTargets,
    full: bool,
) -> Result<Done> {
    let batch = new_build_id();
    let mut ids = BTreeSet::new();
    let matrix: Vec<_> = targets
        .into_iter()
        .map(|(unit, platform, arch)| {
            let id = new_build_id();
            ensure!(ids.insert(id.clone()), "duplicate main build ID");
            Ok(json!({"unit":unit,"platform":platform,"arch":arch,"id":id}))
        })
        .collect::<Result<_>>()?;
    let mut builds = Vec::new();
    let mut errors = Vec::new();
    for entry in &matrix {
        let id = entry["id"].as_str().unwrap();
        let mut body = entry.clone();
        body["purpose"] = "main".into();
        body["batch"] = batch.clone().into();
        body["repo"] = repo.into();
        body["head"] = head.into();
        builds.push(body.clone());
        if full {
            body["matrix"] = json!(matrix);
        }
        match ask(h, Draft::new("req.builder.run", body).v(4)).await {
            Ok(Ok(reply))
                if reply.state == State::Accepted
                    && reply.value.as_ref().is_some_and(|v| v["id"] == id) => {}
            Ok(Ok(reply)) => errors.push(format!(
                "{id}: {}",
                reply.reason.unwrap_or_else(|| "unexpected reply".into())
            )),
            Ok(Err(ask)) => errors.push(format!("{id}: no answer to {ask}")),
            Err(e) => errors.push(format!("{id}: {e}")),
        }
    }
    ensure!(
        errors.is_empty(),
        "main batch {batch} {builds:?}: {}",
        errors.join(", ")
    );
    display(json!({"batch":batch,"builds":builds}))
}
