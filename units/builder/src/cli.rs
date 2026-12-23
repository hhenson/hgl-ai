//! Command front end. A run returns its accepted id. Results arrive on
//! the hub, including the note that starts the next turn.
use crate::{
    build::{Summary, check_build_id, new_build_id},
    lane::{Lane, Settings},
    service::{Builder, Worker, records, resources::IN_FORCE, saved_host, waits_doc},
    waits::Live,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use hgl_ai_kit::{
    Answer, Draft, Hub, HubError, Reply, Running, State, UtcClock,
    command::{Command, Ctx, Done},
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
        let path = ctx.host_file()?;
        let config: HubSettings = settings::load_from(&path, "hub")?;
        tokio::runtime::Runtime::new()?.block_on(async {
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
                "serve" | "shell" => {
                    let mut cfg: Settings = settings::load_from(&path, "builder")?;
                    cfg.waits = Live::of(path);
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
        let _held = crate::lock::FileLock::lock_file(&marker)?;
        let mut record = d.value;
        record["id"] = user.clone().into();
        let result = (|| -> Result<_> {
            let (ws, _) = lane.take(&record, &Default::default())?;
            Ok(lane.exec.shell(&ws, &crate::driver::build_env(id, &ws))?)
        })();
        // The builder frees what the marker still names.
        if lane.free_owned(&user)? {
            std::fs::remove_file(marker)?;
        }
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
    // First, so that no recovered build starts under the host file's figures alone. To
    // the end of the process, so that a change reaches the steps of a handover too.
    let resources = worker.follow_resources(h.clone()).await;
    let mut ownership = worker.start(h.clone()).await?;
    // Deploy takes a new version only from an `up` with the boot that its agent read.
    let boot = way::boot().context("cannot read boot")?;
    let builder = Builder::new(contracts, worker.clone());
    let start = || {
        Builder::service(h.clone())
            .boot(boot, Some(&host))
            .start(builder.clone())
    };
    let mut running = Some(start().await?);
    worker.admit();
    let served: Result<()> = async {
        use futures::StreamExt;
        let mut control = h.doc_watch(&key).await?;
        let requests = serve_requests(&worker, h.as_ref(), &mut running, start);
        tokio::pin!(requests);
        loop {
            tokio::select! {
                result = &mut ownership => { result??; break }
                signal = tokio::signal::ctrl_c() => { signal?; break }
                ended = &mut requests => return ended,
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
    if let Err(error) = worker.withdraw(h.as_ref()).await {
        tracing::warn!(%error, "the last sign of life stays until it is too old");
    }
    let stopped: Result<()> = match running {
        Some(running) => running.stop().await.map_err(Into::into),
        None => Ok(()),
    };
    // Say so now: the exit waits for the running builds.
    if let Some(error) = served.as_ref().err().or(stopped.as_ref().err()) {
        tracing::error!(%error, "the service failed; exiting after the running builds");
    }
    worker.quiesce();
    worker.drained().await;
    worker.share_peaks(h.as_ref()).await;
    ownership.abort();
    resources.abort();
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
    display(
        doc.with_context(|| format!("the builder of {host} has shown no waits"))?
            .value,
    )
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
    let result = match h.doc_get(&key).await {
        Ok(Some(d)) => h.doc_update(&key, value.clone(), d.revision).await,
        Ok(None) => h.doc_create(&key, value.clone()).await,
        Err(e) => Err(e),
    };
    result.with_context(|| format!("run {cmd} on a builder's host as the builder service user"))?;
    display(value)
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
            "--host" if way == "recipe" => b["item"]["host"] = value.clone().into(),
            "--repo" if way == "recipe" => b["item"]["repo"] = value.clone().into(),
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
async fn override_host(h: &dyn Hub, body: &Value) -> Result<Option<String>> {
    let item = &body["item"];
    let id = item["id"].as_str().context("missing override item")?;
    let host = match body["way"].as_str() {
        Some("tree-remove") => id
            .split_once('=')
            .context("expected place key")?
            .0
            .to_owned(),
        Some("end") => saved_host(h, id, false).await?,
        Some("fresh" | "without") => saved_host(h, id, true).await?,
        Some("recipe") if item["host"].is_string() => item["host"].as_str().unwrap().to_owned(),
        _ => return Ok(None),
    };
    ensure!(
        hgl_ai_kit::hub::is_host(&host) && (item["host"].is_null() || item["host"] == host),
        "invalid override host"
    );
    Ok(Some(host))
}
async fn client(h: &dyn Hub, cmd: &str, args: &[String], request: Option<Value>) -> Result<Done> {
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
        // The step figures in force, by host: each builder writes its own.
        "resources" => {
            let names = match args {
                [] => h.doc_keys(IN_FORCE).await?,
                [host] if hgl_ai_kit::hub::is_host(host) => vec![format!("{IN_FORCE}{host}")],
                _ => bail!("builder resources [HOST]"),
            };
            let mut rows = Vec::new();
            for name in names {
                let doc = h.doc_get(&name).await?;
                rows.push(doc.with_context(|| format!("no {name}"))?.value);
            }
            display(rows.into())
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
            let mut draft = Draft::new(format!("req.builder.{cmd}"), b).v(version);
            if cmd == "override"
                && let Some(host) = override_host(h, &draft.body).await?
            {
                draft = draft.host(host);
            }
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
    #[cfg(feature = "integration")]
    fn hub() -> (
        hgl_ai_kit::hub::memory::MemoryHub,
        hgl_ai_kit::clock::ScriptedClock,
    ) {
        let (hub, clock) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let mut layout: Value =
            toml::from_str(include_str!("../../../contracts/builder/hub.toml")).unwrap();
        layout["per_host"] = true.into();
        hub.rights(&layout);
        (hub, clock)
    }
    #[cfg(feature = "integration")]
    fn host_a(
        root: &std::path::Path,
        contracts: &crate::integration::examples::Examples,
    ) -> Settings {
        assert!(contracts.manifest().is_file());
        serde_json::from_value(json!({"host":"host-a","root":root,
            "contracts":contracts.roots()[0],"tree":"unused","checks":"unused",
            "toolchain":"example"}))
        .unwrap()
    }
    /// hgl-ai#3132
    #[cfg(feature = "integration")]
    #[tokio::test(start_paused = true)]
    async fn each_start_gives_the_boot_of_the_host() {
        let (hub, clock) = hub();
        let root = tempfile::tempdir().unwrap();
        let contracts = crate::integration::examples::Examples::new();
        let builder = Arc::new(hub.connect("builder.host-a"));
        let ups = |hub: &hgl_ai_kit::hub::memory::MemoryHub| {
            let mut stored = hub.stored();
            stored.retain(|s| s.subject == "evt.builder.up");
            stored
        };
        // The system can correct the time of its boot between two reads.
        let mut boots = vec![way::boot().unwrap()];
        for start in 1..=2 {
            let service = administer(
                builder.clone(),
                host_a(root.path(), &contracts),
                "serve",
                &[],
            );
            let stop = async {
                hub.until(|h| ups(h).len() == start).await;
                control(builder.as_ref(), "host-a", "handover")
                    .await
                    .unwrap();
            };
            tokio::join!(service, stop).0.unwrap();
            boots.push(way::boot().unwrap());
            clock.advance(chrono::Duration::hours(1));
        }
        for up in ups(&hub) {
            let body = up.decode().unwrap().body;
            let boot = hgl_ai_kit::clock::parse_stamp(body["boot"].as_str().unwrap()).unwrap();
            assert!(boots.contains(&boot), "{boot} is not of {boots:?}");
        }
    }
    /// hgl-ai#3027, hgl-ai#3940
    #[cfg(feature = "integration")]
    #[tokio::test(start_paused = true)]
    async fn serve_goes_on_after_a_hub_error_that_ended_its_requests() {
        for control_state in ["handover", "retired"] {
            let (hub, clock) = hub();
            hub.unit("bridge", "bridge", true);
            let root = tempfile::tempdir().unwrap();
            let contracts = crate::integration::examples::Examples::new();
            let cfg = host_a(root.path(), &contracts);
            let builder = Arc::new(hub.connect("builder.host-a"));
            let service = administer(builder.clone(), cfg, "serve", &[]);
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
                hub.until(|h| ups(h) == 1).await;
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
    #[tokio::test(start_paused = true)]
    async fn only_the_service_user_can_write_local_controls() {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        hub.rights(&toml::from_str(include_str!("../../../contracts/builder/hub.toml")).unwrap());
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

    #[tokio::test(start_paused = true)]
    async fn operator_requests_are_addressed_before_publication() {
        use futures::FutureExt;
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let mut layout: Value =
            toml::from_str(include_str!("../../../contracts/builder/hub.toml")).unwrap();
        layout["per_host"] = true.into();
        hub.rights(&layout);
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
            ("override", vec!["end", copy, "--reason", "stop"], "host-b"),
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
            if let Some(at) = args.iter().position(|a| a == "--repo") {
                assert_eq!(request.body["item"]["repo"], args[at + 1].as_str());
            }
        }
    }

    #[tokio::test]
    async fn a_builder_that_is_down_is_retired_from_another_host() {
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let mut layout: Value =
            toml::from_str(include_str!("../../../contracts/builder/hub.toml")).unwrap();
        layout["per_host"] = true.into();
        hub.rights(&layout);
        let cfg: Settings = serde_json::from_value(json!({"host":"host-b","root":"r","tree":"t",
            "checks":"c","toolchain":"x","contracts":"c",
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
        let b = parse(&[
            "recipe",
            "repository",
            "--repo",
            "hgl_std",
            "--reason",
            "new",
        ])
        .unwrap();
        assert_eq!(b["item"], json!({"id":"repository","repo":"hgl_std"}));
        assert!(parse(&["fresh", "20261218-160000-7a6b5c", "--repo", "hgl_std"]).is_err());
        assert!(parse(&["fresh", "20261218-160000-7a6b5c"]).is_err());
    }
}
