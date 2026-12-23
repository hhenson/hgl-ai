//! `hgl-ai builder`: the builder service of this host (and of the remotes it drives as a
//! proxy), the fleet's builders, and draining or retiring one (docs/build.md).

use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;

use hgl_ai_build::preflight::{self, BuilderMissingTools};
use hgl_ai_build::service::{self, Settings, gate_key};
use hgl_ai_bus::Bus;
use hgl_ai_gh::exec::GhLaunch;
use hgl_ai_proto::build::QueueTime;
use tokio::sync::watch;

use super::{Ctx, EXIT_OK};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Take `build` jobs until SIGTERM or SIGINT (the user service runs this). With
    /// --systemd-notify or --launchd-slot, SIGHUP hands the builder over to its
    /// replacement: no new job; running ones finish. When the binary is replaced, the
    /// managed Linux builder starts its other unit and hands over to it; otherwise it
    /// finishes the running jobs and exits 75 for a restart.
    Run {
        #[arg(long, hide = true)]
        require_seatbelt: bool,
        /// Time to let running builds finish after SIGHUP. Defaults to twice the
        /// longest step time of the recipes this builder serves.
        #[arg(long, value_name = "DURATION", value_parser = super::bridge::handover_timeout)]
        handover_timeout: Option<Duration>,
        /// Wait for systemd's readiness handshake when started as its managed unit.
        #[arg(long, hide = true, conflicts_with = "launchd_slot")]
        systemd_notify: bool,
        /// macOS: started as this LaunchDaemon (`a` or `b`) of the builder's two
        /// (hgl-ai#1122). Exits 0 at once when the other one is selected; otherwise
        /// writes its PID to --ready-file once ready, and hands over on SIGHUP.
        #[arg(long, hide = true, requires = "ready_file", value_parser = launchd_slot)]
        launchd_slot: Option<hgl_ai_install::service::Slot>,
        #[arg(long, hide = true, requires = "launchd_slot")]
        ready_file: Option<std::path::PathBuf>,
    },
    /// Start the other service unit of this builder with the current binary, configuration
    /// and drop-ins, and hand over to it (Linux, run as the builder's account; macOS, run
    /// as the installing owner: its LaunchDaemons).
    Handover {
        /// Print what would change; change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// The fleet's builders, their health and tools confirmed missing for active recipes.
    List,
    /// Queue new jobs on builder LABEL without starting them. Running jobs finish.
    Drain { label: String },
    /// Stop accepting jobs and drop builder LABEL from the list until `resume`.
    Retire { label: String },
    /// Take jobs again.
    Resume { label: String },
}

#[derive(serde::Serialize)]
struct BuilderListing<'a> {
    platform_queued: u32,
    #[serde(flatten)]
    builder: &'a hgl_ai_proto::build::BuilderRecord,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    missing_tools: Vec<BuilderMissingTools>,
}

/// The address a builder's clone of `repo` stores and fetches: its `[forge]` profile's, also
/// for a repository that `github.repos` does not list (hgl-ai#3756). The `[github]` address
/// is for a configuration in which no profile serves `repo`.
pub(super) fn configured_clone_url(cfg: &hgl_ai_config::Config, repo: &str) -> String {
    cfg.forge
        .as_ref()
        .and_then(|forge| forge.resolve_repo(repo).ok())
        .map_or_else(
            || cfg.github.clone_url_for(repo),
            |resolved| resolved.clone_url,
        )
}

/// GitHub's word on whether a pull request is merged or closed, which alone lets a builder
/// purge its verdict keys (BUILD-15). `None` (keys go by age only) where `gh` cannot read
/// GitHub here. Not asked while `HGL_STATE/hold` holds: it can wait.
async fn pr_ended(
    cfg: &hgl_ai_config::Config,
    bus: Arc<Bus>,
) -> Option<hgl_ai_build::store::PrEnded> {
    let s = match hgl_ai_gh::Settings::from_config(cfg) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            tracing::warn!("GitHub settings ({e}): verdict keys go by age only");
            return None;
        }
    };
    // Only a GitHub-served repository asks `gh`, and only it needs the sign-in; a fleet
    // with none starts no `gh` process (hgl-ai#1738). Another forge's repository is read
    // through its own port whatever `gh` can do.
    let github = if s.github_serves_any() {
        match super::gh::gh_client(cfg, GhLaunch::Unattended).await {
            Ok(g) => Ok(Arc::new(g)),
            Err(e) => {
                tracing::warn!(
                    "`gh` cannot read GitHub here ({e}): its verdict keys go by age only"
                );
                Err(e.to_string())
            }
        }
    } else {
        Err("GitHub serves no repository here".to_owned())
    };
    let other = Arc::new(hgl_ai_gh::exec::GhCli::no_github());
    Some(Arc::new(move |repo: String, pr: u64| {
        let (s, bus) = (s.clone(), bus.clone());
        let gh = if s.github_serves(&repo) {
            github.clone()
        } else {
            Ok(other.clone())
        };
        Box::pin(async move {
            if let Ok(Some(h)) = bus.state_get("hold").await {
                return Err(format!("GitHub on hold until {}", h.value.trim()));
            }
            let gh = gh?;
            let p = hgl_ai_gh::gate::fetch_pr(gh.as_ref(), &s, &repo, pr)
                .await
                .map_err(|e| e.to_string())?;
            Ok(p.merged || p.state == "closed")
        })
    }))
}

/// Tell the controller about each `[[builder.remote]]` entry the lanes skip, with
/// `send`. Once per start; a note that cannot be sent is logged.
async fn alert_refused<F, Fut>(cfg: &hgl_ai_config::Config, mut send: F)
where
    F: FnMut(hgl_ai_proto::Note) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let refused = service::refused_remotes(cfg);
    if refused.is_empty() {
        return;
    }
    let to = match hgl_ai_proto::Seat::new(cfg.github.controller.clone()) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("no controller seat to alert ({e})");
            return;
        }
    };
    for (label, why) in refused {
        let sent = match service::refusal_note(&cfg.host, &to, &label, &why) {
            Ok(n) => send(n).await,
            Err(e) => Err(e.to_string()),
        };
        if let Err(e) = sent {
            tracing::warn!("alerting {to} that builder {label} is refused: {e}");
        }
    }
}

/// The alerts first, then the lanes: a configuration whose every entry is refused ends
/// the builder with its error, after the controller has been told why (hgl-ai#555).
async fn lanes_after_alerts<F, Fut>(
    cfg: &hgl_ai_config::Config,
    send: F,
    lanes: impl FnOnce() -> Result<Vec<Arc<service::Lane>>, service::ServiceError>,
) -> Result<Vec<Arc<service::Lane>>, service::ServiceError>
where
    F: FnMut(hgl_ai_proto::Note) -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    alert_refused(cfg, send).await;
    lanes()
}

/// The incoming builder's self-checks before it signals readiness (hgl-ai#1122): every
/// non-provisionable `[builder.sdk]` prefix is a directory, and this host's lanes find every
/// `[builder] toolchains` tool. A failing replacement leaves the incumbent selected.
fn self_checks(cfg: &hgl_ai_config::Config, lanes: &[Arc<service::Lane>]) -> anyhow::Result<()> {
    sdk_check(&cfg.builder.sdk)?;
    for lane in lanes.iter().filter(|l| l.proxy.is_none()) {
        let probe = lane.exec.probe(&cfg.builder.toolchains).map_err(|e| {
            anyhow::anyhow!("builder {}: probing its toolchains: {e:?}", lane.label)
        })?;
        let missing: Vec<&str> = cfg
            .builder
            .toolchains
            .iter()
            .filter(|t| !probe.toolchains.contains_key(*t))
            .map(String::as_str)
            .collect();
        anyhow::ensure!(
            missing.is_empty(),
            "builder {}: [builder] toolchains not found on its PATH: {}",
            lane.label,
            missing.join(", ")
        );
    }
    Ok(())
}

/// Only the two first-use prefixes can be absent, and only as a pair in config.
fn sdk_check(sdk: &std::collections::BTreeMap<String, String>) -> anyhow::Result<()> {
    for (name, prefix) in sdk {
        let path = hgl_ai_config::expand(prefix)?;
        if matches!(name.as_str(), "hgraph-sdks" | "hgraph-deps")
            && sdk.contains_key("hgraph-sdks")
            && sdk.contains_key("hgraph-deps")
            && path
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            continue;
        }
        anyhow::ensure!(
            path.is_dir(),
            "[builder.sdk] {name}: {} is not a directory",
            path.display()
        );
    }
    Ok(())
}

fn launchd_slot(s: &str) -> Result<hgl_ai_install::service::Slot, String> {
    hgl_ai_install::service::Slot::parse(s).ok_or_else(|| "expected `a` or `b`".into())
}

/// A builder daemon launchd restarted after it was retired (hgl-ai#1122): the journal
/// selects the other one. It exits 0, which launchd does not restart.
fn retired_daemon(slot: hgl_ai_install::service::Slot, journal: &std::path::Path) -> bool {
    let text = std::fs::read_to_string(journal).ok();
    hgl_ai_install::service::daemon_pair::retired(slot, text.as_deref())
}

/// The macOS builder daemon's readiness (hgl-ai#1122): its PID in `path`, replaced whole,
/// for the installer to compare with the daemon launchd runs.
fn write_ready(path: &std::path::Path) -> anyhow::Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("--ready-file {} has no directory", path.display()))?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".builder-ready.{}", std::process::id()));
    std::fs::write(&tmp, format!("{}\n", std::process::id()))?;
    std::fs::rename(&tmp, path).map_err(|e| anyhow::anyhow!("writing {}: {e}", path.display()))?;
    Ok(())
}

/// SIGTERM or SIGINT stops the builder. With `handover` (its A/B units, hgl-ai#1122)
/// SIGHUP hands it over, installed before readiness; otherwise SIGHUP keeps its default
/// (the process ends and its service manager restarts it: launchd, Podman).
fn builder_signals(
    handover: bool,
) -> std::io::Result<(watch::Receiver<bool>, watch::Receiver<bool>)> {
    let (tx, rx) = watch::channel(false);
    let (hup_tx, hup_rx) = watch::channel(false);
    #[cfg(unix)]
    let mut hup = handover
        .then(|| tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()))
        .transpose()?;
    #[cfg(not(unix))]
    let _ = handover;
    tokio::spawn(async move {
        let shutdown = super::bridge::shutdown_signal();
        tokio::pin!(shutdown);
        #[cfg(unix)]
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                Some(()) = async { match hup.as_mut() { Some(h) => h.recv().await, None => std::future::pending().await } } => {
                    tracing::info!("handover requested: no new job; running builds finish");
                    hup_tx.send_replace(true);
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _keep = hup_tx;
            shutdown.await;
        }
        tracing::info!("stopping: cancelling running builds");
        let _ = tx.send(true);
    });
    Ok((rx, hup_rx))
}

// Keep the decisions of the incoming and outgoing daemons separate.
// A report only describes the launchd PID with this exact start token.
#[cfg(target_os = "macos")]
pub(crate) fn serving_mode(dir: &std::path::Path, pid: u32) -> Option<String> {
    let process = hgl_ai_cap::procs::Process::open(pid).ok()?;
    let token = process.start_token().ok()?;
    let key = format!("{pid} {token} ");
    let mode = ["a", "b", "legacy"].into_iter().find_map(|slot| {
        std::fs::read_to_string(dir.join(format!("builder-steps-{slot}")))
            .ok()?
            .strip_prefix(&key)?
            .strip_suffix('\n')
            .map(str::to_owned)
    })?;
    (process.start_token().ok()? == token).then_some(mode)
}

pub async fn run(ctx: &Ctx, args: Args, notify_socket: Option<OsString>) -> anyhow::Result<i32> {
    if let Cmd::Handover { dry_run } = args.cmd {
        return handover(ctx, dry_run);
    }
    if matches!(args.cmd, Cmd::Run { .. }) {
        super::raise_nofile("builder");
    }
    let _config = matches!(args.cmd, Cmd::Run { .. })
        .then(|| super::client::relabel::guard_client(ctx))
        .transpose()?;
    if let Cmd::Run {
        launchd_slot: Some(slot),
        ..
    } = &args.cmd
    {
        anyhow::ensure!(
            cfg!(target_os = "macos"),
            "--launchd-slot runs a macOS builder daemon"
        );
        let journal = hgl_ai_install::service::daemon_pair::journal_path(
            hgl_ai_install::service::Service::Builder,
        );
        if retired_daemon(*slot, &journal) {
            tracing::info!(
                "this builder daemon (slot {}) was handed over from; the other one serves",
                slot.letter()
            );
            return Ok(EXIT_OK);
        }
    }
    let notify_socket = match &args.cmd {
        Cmd::Run {
            systemd_notify: true,
            ..
        } => {
            anyhow::ensure!(
                cfg!(target_os = "linux"),
                "systemd builder readiness requires Linux"
            );
            Some(
                notify_socket
                    .ok_or_else(|| anyhow::anyhow!("systemd did not supply a readiness socket"))?,
            )
        }
        _ => None,
    };
    let cfg = ctx.load_config()?;
    if matches!(
        args.cmd,
        Cmd::Run {
            require_seatbelt: true,
            ..
        }
    ) {
        use hgl_ai_seatbelt::probe::NodeCanary;
        if hgl_ai_seatbelt::probe::require_with(
            hgl_ai_seatbelt::Role::BuilderStep,
            &hgl_ai_seatbelt::probe::FetchProbe {
                config: Some(&cfg),
                ..Default::default()
            },
        )?
        .node
            == Some(NodeCanary::NotFound)
        {
            tracing::warn!(
                "Seatbelt: {}; steps that need node will not run",
                NodeCanary::NotFound.line()
            );
        }
        // The dependency fetch runs before every build's steps (hgl-ai#555), with the real
        // fetchers (hgl-ai#611): each local lane probes it on its own fetch cache and
        // rustup home once its takeover provisioned them, and a failing tool stops the
        // lane, named (docs/build.md BUILD-19, hgl-ai#778).
    }
    if matches!(args.cmd, Cmd::Run { .. }) {
        super::client::require_legacy_mode(&cfg)?;
    }
    // The builder's own hub user, where it has one: it alone writes the verdicts.
    let builder_cred =
        match (&args.cmd, &cfg.builder.credential) {
            (Cmd::Run { .. }, Some(p)) => {
                let path = hgl_ai_config::expand(p)?;
                Some(hgl_ai_bus::read_credential(&path)?.ok_or_else(|| {
                    anyhow::anyhow!("[builder] credential {}: empty", path.display())
                })?)
            }
            _ => None,
        };
    let bus = match &builder_cred {
        Some(c) => Bus::connect_configured(&cfg, Some(c.clone())).await?,
        None => Bus::connect(&cfg).await?,
    };
    match args.cmd {
        Cmd::Handover { .. } => unreachable!("handled above"),
        Cmd::Run {
            require_seatbelt,
            handover_timeout,
            systemd_notify,
            launchd_slot,
            ready_file,
        } => {
            // A lane serves only as a `builder` hub user, or as any client of a hub with
            // one shared token; with a seat's user none starts (docs/build.md BUILD-16).
            // The hub, not the file, says which: a bare NKey seed names no role. This
            // comes before the lanes and the readiness a handover waits for, so the
            // outgoing builder keeps its labels.
            let token = match &builder_cred {
                Some(c) => c.is_token(),
                None => {
                    hgl_ai_bus::read_credential(&cfg.token_file()?)?.is_some_and(|c| c.is_token())
                }
            };
            let verdict_write_denial = if token {
                None
            } else {
                hgl_ai_build::store::verdict_write_denial(&bus, &cfg.host).await?
            };
            service::require_builder_role(verdict_write_denial.as_deref())?;
            // A refused entry is skipped, not fatal: the others serve (hgl-ai#555).
            let lanes = lanes_after_alerts(
                &cfg,
                |n| {
                    let bus = &bus;
                    async move { bus.send(&n).await.map(drop).map_err(|e| e.to_string()) }
                },
                || {
                    service::configured_lanes(
                        &cfg,
                        service::ssh_program(),
                        require_seatbelt,
                        hgl_ai_build::exec::ssh::Conn::new,
                    )
                },
            )
            .await?;
            #[cfg(target_os = "macos")]
            if require_seatbelt && let Some(local) = lanes.iter().find(|l| l.label == cfg.host) {
                use hgl_ai_install::service::Slot;
                let slot = match launchd_slot {
                    Some(Slot::A) => "a",
                    Some(Slot::B) => "b",
                    None => "legacy",
                };
                let pid = std::process::id();
                let path = cfg.data_dir()?.join(format!("builder-steps-{slot}"));
                let staged = path.with_extension("new");
                // Readers see the whole previous or next mode, never a partial write.
                local.report_step_mode(move |mode| {
                    if let Err(e) = hgl_ai_cap::procs::Process::open(pid)
                        .and_then(|p| p.start_token())
                        .and_then(|token| {
                            std::fs::write(&staged, format!("{pid} {token} {mode}\n"))
                        })
                        .and_then(|()| std::fs::rename(&staged, &path))
                    {
                        tracing::warn!("cannot report serving step mode: {e}");
                    }
                });
            }
            for lane in &lanes {
                lane.follow_figures(&ctx.config_path()?);
            }
            // A remote's master takes a direct LAN path when one proves the remote's
            // identity, else Tailscale (hgl-ai#1159, docs/lan-paths.md).
            let router = Arc::new(hgl_ai_build::exec::route::Router::new(
                cfg.lan.clone(),
                service::ssh_program(),
            ));
            for conn in lanes.iter().filter_map(|l| l.conn.as_ref()) {
                conn.route_via(router.clone());
            }
            let config = cfg.clone();
            let bus = Arc::new(bus);
            let pr_ended = if cfg.builder.image_digest.is_none() {
                pr_ended(&cfg, bus.clone()).await
            } else {
                None
            };
            let settings = Settings {
                author: hgl_ai_config::install::InstallProfile::load()?.builder_git,
                clone_url: Arc::new(move |r: &str| configured_clone_url(&config, r)),
                toolchains: cfg.builder.toolchains.clone(),
                heartbeat: service::HEARTBEAT,
                verdict_write_denial,
                pr_ended,
                // Its service manager starts it beside an outgoing builder (hgl-ai#1122).
                wait_for_outgoing: systemd_notify || ready_file.is_some(),
                handover_timeout,
            };
            let (rx, hup) = builder_signals(systemd_notify || ready_file.is_some())?;
            if (systemd_notify || launchd_slot.is_some())
                && let Some(restarts) = super::server::real_system(ctx).ok().and_then(|sys| {
                    hgl_ai_install::service::builder_restarts(
                        &sys,
                        std::process::id(),
                        launchd_slot,
                    )
                })
            {
                for lane in &lanes {
                    lane.set_service_restarts(restarts.clone());
                }
            }
            if let Some(socket) = notify_socket {
                // Connected, configured and checked: the installer may hand over now.
                self_checks(&cfg, &lanes)?;
                super::bridge::notify_ready(&socket)?;
            }
            if let Some(path) = &ready_file {
                // The same readiness for the macOS installer, which waits for this file.
                self_checks(&cfg, &lanes)?;
                write_ready(path)?;
            }
            // A replaced binary (hgl-ai#1136): the managed builder starts its other unit
            // and hands over to it (hgl-ai#1122; that unit's installer sends this one
            // SIGHUP). Otherwise, or when that fails, it finishes its running jobs and
            // exits 75 for its service manager to restart it.
            let mut replaced = hgl_ai_bus::upgrade::watch_binary();
            let (drain_tx, drain) = watch::channel(false);
            let successor = if systemd_notify {
                let sys = super::server::real_system(ctx)?;
                #[cfg(target_os = "linux")]
                hgl_ai_install::service::standby::serve(
                    &sys,
                    hgl_ai_install::service::Service::Builder,
                );
                Some(sys)
            } else {
                None
            };
            let upgrade = tokio::spawn(async move {
                hgl_ai_bus::upgrade::fired(&mut replaced).await;
                let handed = match successor {
                    None => false,
                    Some(sys) => {
                        let pid = std::process::id();
                        let start = move || {
                            hgl_ai_install::service::hand_over_on_upgrade(
                                &sys,
                                hgl_ai_install::service::Service::Builder,
                                pid,
                            )
                            .map_err(|e| e.to_string())
                        };
                        match tokio::task::spawn_blocking(start).await {
                            Ok(Ok(())) => true,
                            Ok(Err(e)) => {
                                tracing::warn!(
                                    "starting the replacement builder: {e}; restarting in place"
                                );
                                false
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "starting the replacement builder: {e}; restarting in place"
                                );
                                false
                            }
                        }
                    }
                };
                if !handed {
                    let _ = drain_tx.send(true);
                }
            });
            service::serve_with(bus, lanes, settings, rx.clone(), hup, drain.clone()).await?;
            upgrade.abort();
            if *drain.borrow() && !*rx.borrow() {
                return Ok(hgl_ai_bus::upgrade::EXIT_RESTART);
            }
        }
        Cmd::List => {
            let builders = bus.builders().await?;
            let depth = hgl_ai_build::request::queue_depth(&bus, &builders).await?;
            if !ctx.json && !depth.is_empty() {
                println!("{}", super::build::queue_line(&depth));
            }
            let mut missing_by_builder: std::collections::BTreeMap<
                String,
                Vec<BuilderMissingTools>,
            > = std::collections::BTreeMap::new();
            for gap in preflight::active_tool_gaps_for_builders(
                &bus,
                &builders,
                chrono::Utc::now().timestamp(),
            )
            .await?
            {
                missing_by_builder
                    .entry(gap.builder.clone())
                    .or_default()
                    .push(gap);
            }
            for b in builders {
                let missing_tools = missing_by_builder.remove(&b.label).unwrap_or_default();
                if ctx.json {
                    println!(
                        "{}",
                        serde_json::to_string(&BuilderListing {
                            builder: &b,
                            platform_queued: depth[&b.platform],
                            missing_tools,
                        })?
                    );
                    continue;
                }
                let via = b
                    .proxy
                    .as_deref()
                    .map(|p| format!(" via {p}"))
                    .unwrap_or_default();
                let power = b
                    .power
                    .paused()
                    .map(|p| format!(" {p}"))
                    .unwrap_or_default();
                let window = b.restart_window;
                let health = if !b.reachable
                    && window.is_some_and(|w| w.expects_outage(chrono::Utc::now()))
                {
                    "expected restart".to_string()
                } else if b.reachable {
                    // A reachable builder's reason: leftovers it cannot remove (hgl-ai#1250).
                    match &b.reason {
                        Some(why) => format!("reachable ({why})"),
                        None => "reachable".to_string(),
                    }
                } else {
                    format!("unreachable ({})", b.reason.as_deref().unwrap_or("?"))
                };
                let restart = window
                    .map(|w| format!(" restart window {} to {}", w.starts_at, w.ends_at))
                    .unwrap_or_default();
                let boot = b
                    .remote_boot
                    .map_or_else(String::new, |boot| match boot.previous_at {
                        Some(previous) => {
                            format!(" remote reboot {} (previous boot {previous})", boot.at)
                        }
                        None => format!(" remote boot {}", boot.at),
                    });
                let free = b.free_gb.map(|g| format!(" free {g}G")).unwrap_or_default();
                let mut tools: Vec<String> = b
                    .toolchains
                    .iter()
                    .map(|(k, v)| format!("{k}: {v}"))
                    .collect();
                tools.extend(sdk_text(&b));
                let queue = b.queue.as_ref().map(queue_text).unwrap_or_default();
                let handover = b
                    .outgoing
                    .as_ref()
                    .map(|o| format!(" handover: outgoing PID {} has {} jobs left", o.pid, o.jobs))
                    .unwrap_or_default();
                // Taking the remote over (hgl-ai#1712): its running builds finish first.
                let handover = if b.takeover_pending {
                    format!("{handover} remote takeover pending")
                } else {
                    handover
                };
                let waiting = b
                    .waiting
                    .as_ref()
                    .map(|w| format!(" queued {} ({})", w.jobs, w.reason))
                    .unwrap_or_default();
                let missing = if missing_tools.is_empty() {
                    String::new()
                } else {
                    format!(
                        "; missing tools for active recipes: {}",
                        missing_tools
                            .iter()
                            .map(preflight::detail)
                            .collect::<Vec<_>>()
                            .join("; ")
                    )
                };
                // Serial or parallel steps, and why, without root (hgl-ai#2364).
                let steps = b
                    .step_mode
                    .as_deref()
                    .map(|m| format!("; steps: {m}"))
                    .unwrap_or_default();
                println!(
                    "{} {} {}{via} {}{power} {health} busy {}/{}{waiting}{free}{queue}{handover}{restart}{boot}{steps}; hgl-ai {}{}{missing}",
                    b.label,
                    b.platform,
                    b.executor,
                    b.state,
                    b.busy,
                    b.slots,
                    preflight::reader_version(&b),
                    if tools.is_empty() {
                        String::new()
                    } else {
                        format!("; {}", tools.join("; "))
                    }
                );
            }
        }
        Cmd::Drain { label } => {
            bus.state_put(&gate_key(&label), "drain").await?;
            println!("builder {label}: draining");
        }
        Cmd::Retire { label } => {
            bus.state_put(&gate_key(&label), "retire").await?;
            println!("builder {label}: retiring");
        }
        Cmd::Resume { label } => {
            bus.state_del(&gate_key(&label)).await?;
            println!("builder {label}: active");
        }
    }
    Ok(EXIT_OK)
}

/// What `builder list` says of a builder's `[builder.sdk]` keys (hgl-ai#1690): their names,
/// never their paths; nothing for an older builder that does not report them.
fn sdk_text(b: &hgl_ai_proto::build::BuilderRecord) -> Option<String> {
    let list = |names: &std::collections::BTreeSet<String>| {
        if names.is_empty() {
            "none".into()
        } else {
            names
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    let mut text = format!("sdk: {}", list(b.sdks.as_ref()?));
    if !b.provisions.is_empty() {
        text.push_str(&format!("; provisions: {}", list(&b.provisions)));
    }
    if let Some(tags) = &b.hgraph_sdk_tags {
        if !tags.is_empty() && !b.provisions.contains("hgraph-sdks") {
            text.push_str("; read-only SDK cache, provisioning disabled");
        }
        text.push_str(&format!("; hgraph-sdks tags: {}", list(tags)));
    }
    Some(text)
}

/// What `builder list` says of a builder's queue time: how long its recent jobs waited to start.
fn queue_text(q: &QueueTime) -> String {
    use hgl_ai_build::summary::ms;
    format!(
        " queue last {} mean {} max {} over {} jobs",
        ms(q.last_ms),
        ms(q.mean_ms),
        ms(q.max_ms),
        q.jobs
    )
}

/// `builder handover`: the other unit with this builder's current unit and drop-ins; on
/// macOS the other LaunchDaemon with the selected one's plist (the owner's root steps,
/// printed with --dry-run).
fn handover(ctx: &Ctx, dry_run: bool) -> anyhow::Result<i32> {
    let real = super::server::real_system(ctx)?;
    if hgl_ai_install::System::env(&real).os == hgl_ai_install::Os::MacOs {
        hgl_ai_install::client::macos::handover(
            &real,
            hgl_ai_install::service::Service::Builder,
            dry_run,
        )
        .map_err(super::server::lift)?;
        return Ok(EXIT_OK);
    }
    let dry = hgl_ai_install::DryRun::new(&real);
    let sys: &dyn hgl_ai_install::System = if dry_run { &dry } else { &real };
    hgl_ai_install::service::handover(sys, hgl_ai_install::service::Service::Builder)
        .map_err(super::server::lift)?;
    Ok(EXIT_OK)
}

/// What `seatbelt-probe fetch` (and so `doctor`) probes for this host's builder: its
/// lane's current roots (docs/build.md BUILD-19) where it has them, and whether it
/// builds no Rust (`[builder] rust = false`), whose own rustup home has no default.
// Called by `seatbelt-probe`, a macOS command.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn fetch_probe_lane(
    cfg: Option<&hgl_ai_config::Config>,
) -> (Option<hgl_ai_seatbelt::StepRoots>, bool) {
    let Some(cfg) = cfg else {
        return (None, false);
    };
    let roots = cfg
        .work_root()
        .ok()
        .and_then(|w| hgl_ai_build::exec::local::lane_probe_roots(&w.join("builder")));
    (roots, !cfg.builder.rust)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// hgl-ai#778 r3 7223: doctor's fetch probe reads the builder's lane: its current
    /// roots, and `[builder] rust = false`, so an unseeded lane's Cargo canary is skipped.
    #[test]
    fn the_doctor_fetch_probe_follows_the_lane() {
        let (roots, no_rust) = fetch_probe_lane(None);
        assert!(roots.is_none() && !no_rust);
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = hgl_ai_config::Config::new("lab1");
        cfg.paths.work_root = dir.path().display().to_string();
        let (roots, no_rust) = fetch_probe_lane(Some(&cfg));
        assert!(
            roots.is_none() && !no_rust,
            "no lane yet: the account's roots"
        );
        std::fs::create_dir_all(dir.path().join("builder")).unwrap();
        std::fs::write(dir.path().join("builder/generation"), "4\n").unwrap();
        cfg.builder.rust = false;
        let (roots, no_rust) = fetch_probe_lane(Some(&cfg));
        let roots = roots.unwrap();
        assert_eq!(roots.fetch, dir.path().join("builder/fetch.4"));
        assert_eq!(roots.cache, dir.path().join("builder/stepcache.4"));
        assert!(no_rust);
    }

    /// hgl-ai#1690: `builder list` shows a builder's `[builder.sdk]` key names, and
    /// nothing for an older builder that does not report them.
    #[test]
    fn the_list_shows_sdk_key_names() {
        let mut b: hgl_ai_proto::build::BuilderRecord = serde_json::from_value(serde_json::json!({
            "label": "mac192", "inbox": "builder-mac192", "platform": "macos",
            "executor": "local", "reachable": true, "state": "active", "slots": 4,
            "busy": 0, "updated_at": "20261211T000000Z"
        }))
        .unwrap();
        assert_eq!(sdk_text(&b), None);
        b.sdks = Some(Default::default());
        assert_eq!(sdk_text(&b).as_deref(), Some("sdk: none"));
        b.sdks = Some(["hgraph-sdks".to_string(), "hgraph".to_string()].into());
        assert_eq!(sdk_text(&b).as_deref(), Some("sdk: hgraph, hgraph-sdks"));
        b.hgraph_sdk_tags = Some(Default::default());
        assert!(sdk_text(&b).unwrap().ends_with("hgraph-sdks tags: none"));
        b.hgraph_sdk_tags = Some(["0.9.35".into(), "0.9.34".into()].into());
        assert!(
            sdk_text(&b)
                .unwrap()
                .contains("read-only SDK cache, provisioning disabled")
        );
        b.provisions.insert("hgraph-sdks".into());
        assert!(!sdk_text(&b).unwrap().contains("read-only"));
        assert!(
            sdk_text(&b)
                .unwrap()
                .ends_with("hgraph-sdks tags: 0.9.34, 0.9.35")
        );
    }

    /// hgl-ai#1321: `builder list` says how long a host's recent jobs waited to start.
    #[test]
    fn the_list_shows_the_queue_time() {
        let q = QueueTime {
            jobs: 3,
            last_ms: 1_200,
            mean_ms: 3_000,
            max_ms: 61_000,
        };
        assert_eq!(
            queue_text(&q),
            " queue last 1.2s mean 3.0s max 61s over 3 jobs"
        );
    }

    /// hgl-ai#1122, macOS: a daemon launchd restarts after it was handed over from exits
    /// at once; the selected one, or the incoming one of a start, runs.
    #[test]
    fn a_retired_builder_daemon_exits_and_the_selected_one_runs() {
        use hgl_ai_install::service::Slot;
        let d = tempfile::tempdir().unwrap();
        let journal = d.path().join("builder.slot");
        assert!(!retired_daemon(Slot::A, &journal), "no journal");
        std::fs::write(&journal, "start b\n").unwrap();
        assert!(!retired_daemon(Slot::A, &journal));
        assert!(!retired_daemon(Slot::B, &journal));
        std::fs::write(&journal, "switch b\n").unwrap();
        assert!(retired_daemon(Slot::A, &journal));
        std::fs::write(&journal, "b\n").unwrap();
        assert!(retired_daemon(Slot::A, &journal));
        assert!(!retired_daemon(Slot::B, &journal));
    }

    /// The ready file holds this process's PID, written whole.
    #[test]
    fn the_ready_file_names_this_process() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join(".local/share/hgl-ai/builder-b.ready");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "1\n").unwrap();
        write_ready(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{}\n", std::process::id())
        );
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );
    }

    /// hgl-ai#1122: readiness needs every `[builder.sdk]` prefix to exist.
    #[test]
    fn an_sdk_prefix_that_is_not_a_directory_fails_readiness() {
        let d = tempfile::tempdir().unwrap();
        let mut sdk = std::collections::BTreeMap::new();
        sdk.insert("hgraph".to_string(), d.path().display().to_string());
        sdk_check(&sdk).unwrap();
        for name in ["hgraph-sdks", "hgraph-deps"] {
            sdk.insert(name.to_string(), d.path().join(name).display().to_string());
        }
        sdk_check(&sdk).unwrap();
        sdk.insert(
            "missing".to_string(),
            d.path().join("gone").display().to_string(),
        );
        let e = sdk_check(&sdk).unwrap_err().to_string();
        assert!(e.contains("[builder.sdk] missing"), "{e}");
    }

    #[test]
    fn checkout_urls_come_from_the_resolved_forge_profile() {
        let mut cfg: hgl_ai_config::Config = toml::from_str(
            r#"
host = "test"
[forge]
default_profile = "main"
[forge.profiles.main]
provider = "forgejo"
owner = "acme"
web_base = "https://forge.example.test/root"
api_base = "https://forge.example.test/root/api/v1"
clone_url = "https://forge.example.test/root/{owner}/{repo}.git"
"#,
        )
        .unwrap();
        cfg.github.repos.push("demo".into());
        assert_eq!(
            configured_clone_url(&cfg, "demo"),
            "https://forge.example.test/root/acme/demo.git"
        );
    }

    /// hgl-ai#559 review (r5 4): with no local builder and every remote refused, the
    /// builder ends with an error, and the controller has its alert first.
    #[tokio::test]
    async fn an_all_refused_configuration_alerts_before_it_fails() {
        let mut cfg = hgl_ai_config::Config::new("hub");
        cfg.builder.local = false;
        cfg.builder.remote.push(
            toml::from_str("platform = 'macos'\nssh = 'mac192'\nlabel = 'mac192'\nwork_dir = '/w'\nshell = 'sh'")
                .unwrap(),
        );
        let sent = std::cell::RefCell::new(Vec::new());
        let result = lanes_after_alerts(
            &cfg,
            |n| {
                sent.borrow_mut().push(n);
                async { Ok(()) }
            },
            || {
                assert_eq!(sent.borrow().len(), 1, "the lanes came before the alert");
                service::lanes_with(&cfg, "ssh".into(), |_, _, _, _, _| {
                    panic!("a refused remote was connected")
                })
            },
        )
        .await;
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("every [[builder.remote]] is refused")
        );
        let sent = sent.into_inner();
        assert_eq!(sent[0].recipient.as_str(), cfg.github.controller);
        assert!(
            sent[0].body.contains("builder entry mac192 refused"),
            "{}",
            sent[0].body
        );
    }
}
