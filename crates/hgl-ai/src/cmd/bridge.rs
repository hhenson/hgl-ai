//! `hgl-ai bridge run [--seat NAME ...]`: the bridge daemon (docs/design.md §2, §4).

use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hgl_ai_bridge::children::{KillChild, Request};
use hgl_ai_bridge::{Bridge, Options, RunState, Statvfs};
use hgl_ai_bus::Bus;
use hgl_ai_config::{Config, SeatConfig};
use hgl_ai_gh::Settings;
use hgl_ai_gh::exec::{GhCli, GhLaunch};
use hgl_ai_gh::forge::{self, BranchPulls, Forge};
use hgl_ai_gh::task_pr::{branch_pr_head, merged_branch, posted_ready, task_branch_head};
use hgl_ai_install::service::{Service, Slot, daemon_pair};
use hgl_ai_install::{DryRun, Os, RealSystem, System};
use hgl_ai_proto::Seat;
use hgl_ai_roles::{Deps, IssueTitle, PostedReady, Service as Roles};
use hgl_ai_tree::{Git, Trees};
use tokio::sync::watch;
use tokio::time::Instant;

use super::{Ctx, EXIT_OK};

mod review_recipe;

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Serve this host's seats. SIGHUP drains them for a replacement bridge; so does a
    /// replaced binary, after which the bridge exits 75 for a restart unless another
    /// service slot took the seats.
    Run(RunArgs),
    /// Show the fleet's bridges, their seats and any handover in progress.
    Status,
    /// Ask the bridge to send the live turn and child PID/start pairs to operator.
    Children {
        #[arg(long)]
        seat: Seat,
    },
    /// Record a request to end one child. Use the operator NKey trusted by
    /// bridge.turn_operator_keys and the identifiers from the operator note.
    KillChild {
        #[arg(long)]
        seat: Seat,
        #[arg(long)]
        turn: String,
        #[arg(long)]
        pid: u32,
        #[arg(long)]
        start: u64,
        #[arg(long)]
        reason: String,
    },
    /// Start the standby bridge and hand over each seat as it becomes idle.
    Handover {
        /// Print the service steps without applying them.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(clap::Args)]
struct RunArgs {
    /// Serve only this seat (repeatable); default: every configured seat except
    /// controllers, which are interactive.
    #[arg(long = "seat", value_name = "NAME")]
    seats: Vec<Seat>,
    /// Time to let running turns finish after SIGHUP (defaults to the turn timeout).
    #[arg(long, value_name = "DURATION", value_parser = handover_timeout)]
    handover_timeout: Option<Duration>,
    /// Stay idle when no seats are configured instead of exiting 1, and reload when
    /// seats are added. Implied by the service manager flags, `--require-seatbelt`,
    /// and `--record-sign-in`.
    #[arg(long, hide = true)]
    daemon: bool,
    /// Record the installed macOS bridge's sign-in checks for doctor.
    #[arg(long, hide = true)]
    record_sign_in: bool,
    /// Validate the installed macOS seat profile before serving.
    #[arg(long, hide = true)]
    require_seatbelt: bool,
    /// Wait for systemd's readiness handshake when started as its managed unit.
    #[arg(long, hide = true, conflicts_with = "launchd_slot")]
    systemd_notify: bool,
    /// The macOS LaunchDaemon's position in the A/B pair.
    #[arg(long, hide = true, requires = "ready_file", value_parser = launchd_slot)]
    launchd_slot: Option<Slot>,
    #[arg(long, hide = true, requires = "launchd_slot")]
    ready_file: Option<PathBuf>,
}

fn launchd_slot(s: &str) -> Result<Slot, String> {
    Slot::parse(s).ok_or_else(|| "expected `a` or `b`".into())
}

pub(super) fn handover_timeout(s: &str) -> Result<Duration, String> {
    hgl_ai_config::parse_duration(s)
        .filter(|d| !d.is_zero() && Instant::now().checked_add(*d).is_some())
        .ok_or_else(|| "expected a positive duration such as 30s or 2h".into())
}

pub async fn run(ctx: &Ctx, args: Args, notify_socket: Option<OsString>) -> anyhow::Result<i32> {
    match args.cmd {
        Cmd::Run(a) => Box::pin(serve(ctx, a, notify_socket)).await,
        Cmd::Status => super::state::bridge_status(ctx).await,
        Cmd::Children { seat } => child_request(ctx, seat, Request::List).await,
        Cmd::KillChild {
            seat,
            turn,
            pid,
            start,
            reason,
        } => {
            child_request(
                ctx,
                seat,
                Request::Kill(KillChild {
                    turn,
                    pid,
                    start,
                    reason,
                }),
            )
            .await
        }
        Cmd::Handover { dry_run } => handover(ctx, dry_run),
    }
}

async fn child_request(ctx: &Ctx, seat: Seat, request: Request) -> anyhow::Result<i32> {
    let note = request.note(seat).map_err(anyhow::Error::msg)?;
    let cfg = ctx.load_config()?;
    let bus = Bus::connect(&cfg).await?;
    anyhow::ensure!(
        bus.nkey_public()
            .is_some_and(|key| cfg.bridge.turn_operator_keys.contains(&key)),
        "use the operator credential and configure its public NKey in bridge.turn_operator_keys on the client and target bridge"
    );
    // Consecutive listings have identical bodies but need fresh observations.
    let id = format!("turn-child/{}", hgl_ai_bridge::holder::random_id());
    let receipt = bus.send_with_id(&note, &id).await?;
    println!(
        "Recorded request {}. The bridge reports the outcome to operator.",
        receipt.seq
    );
    Ok(EXIT_OK)
}

fn handover(ctx: &Ctx, dry_run: bool) -> anyhow::Result<i32> {
    let real = super::server::real_system(ctx)?;
    let result = if real.env().os == Os::MacOs {
        hgl_ai_install::client::macos::handover(&real, Service::Bridge, dry_run)
    } else {
        let dry = DryRun::new(&real);
        let sys: &dyn System = if dry_run { &dry } else { &real };
        hgl_ai_install::service::handover(sys, Service::Bridge)
    };
    result.map_err(super::server::lift)?;
    Ok(EXIT_OK)
}

async fn serve(ctx: &Ctx, a: RunArgs, notify_socket: Option<OsString>) -> anyhow::Result<i32> {
    if let Some(slot) = a.launchd_slot {
        anyhow::ensure!(cfg!(target_os = "macos"), "--launchd-slot requires macOS");
        anyhow::ensure!(
            !a.seats.iter().any(|s| s.is_screen() || s.is_precheck()),
            "the screen and precheck run as separate services"
        );
        if retired_launchd_slot(slot, &launchd_journal()) {
            tracing::info!(?slot, "the other bridge daemon serves");
            return Ok(EXIT_OK);
        }
    }
    super::raise_nofile("bridge");
    let _config = super::client::relabel::guard_client(ctx)?;
    if a.require_seatbelt {
        hgl_ai_seatbelt::probe::require_with(
            hgl_ai_seatbelt::Role::Seat,
            &hgl_ai_seatbelt::probe::FetchProbe {
                config: Some(&ctx.load_config()?),
                ..Default::default()
            },
        )?;
    }
    if a.seats.iter().any(Seat::is_precheck) {
        anyhow::ensure!(
            a.seats == [Seat::precheck()] && !a.systemd_notify,
            "precheck runs as its own bridge service"
        );
        anyhow::ensure!(
            !a.require_seatbelt,
            "the installed seat profile cannot be requested for the dedicated precheck service"
        );
        let cfg = ctx.load_config()?;
        hgl_ai_bus::privilege::check_service_seat(&cfg, &Seat::precheck())?;
        let path = cfg
            .precheck
            .credential_file
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("set precheck.credential_file"))?;
        let credential = hgl_ai_bus::read_credential(&hgl_ai_config::expand(path)?)?;
        anyhow::ensure!(
            matches!(&credential, Some(hgl_ai_bus::Credential::Nkey { role, .. })
                if role.as_deref() == Some("precheck")),
            "precheck needs its own precheck-role hub credential"
        );
        let mailbox = Bus::connect_with(&cfg.hub.url, credential).await?;
        let host = Bus::connect(&cfg).await?;
        let (rx, replaced) = stop_on_signal_or_upgrade();
        hgl_ai_roles::precheck::serve(cfg, host, mailbox, rx).await?;
        return Ok(exit_code(&replaced));
    }
    let notify_socket = if a.systemd_notify {
        anyhow::ensure!(
            cfg!(target_os = "linux"),
            "systemd bridge readiness requires Linux"
        );
        anyhow::ensure!(
            !a.seats.iter().any(Seat::is_screen),
            "the screen is a separate service"
        );
        Some(
            notify_socket
                .ok_or_else(|| anyhow::anyhow!("systemd did not supply a readiness socket"))?,
        )
    } else {
        None
    };
    if a.seats.iter().any(Seat::is_screen) {
        Box::pin(serve_screen(ctx, a)).await
    } else {
        Box::pin(serve_seats(ctx, a, notify_socket)).await
    }
}

async fn serve_screen(ctx: &Ctx, a: RunArgs) -> anyhow::Result<i32> {
    anyhow::ensure!(
        a.seats == [Seat::screen()],
        "the screen runs as its own bridge service"
    );
    let cfg = ctx.load_config()?;
    hgl_ai_bus::privilege::check_service_seat(&cfg, &Seat::screen())?;
    super::client::require_legacy_mode(&cfg)?;
    let settings = cfg
        .screen
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("missing [screen]"))?;
    let controller = cfg.screen_controller()?.ok_or_else(|| {
        anyhow::anyhow!("set github.screen_intake to screen and provision the hub")
    })?;
    let cred = hgl_ai_bus::read_credential(&hgl_ai_config::expand(&settings.credential_file)?)?;
    anyhow::ensure!(
        matches!(&cred, Some(hgl_ai_bus::Credential::Nkey { role, .. })
            if role.as_deref() == Some("screen")),
        "the screen needs its own screen-role hub credential"
    );
    let screen = Bus::connect_configured(&cfg, cred).await?;
    let bus = Bus::connect(&cfg).await?;
    let bridge = build_bridge(ctx, &cfg, bus, a.require_seatbelt, None)?;
    let (rx, replaced) = stop_on_signal_or_upgrade();
    hgl_ai_roles::screen::run_screen(bridge, screen, controller, rx).await?;
    Ok(exit_code(&replaced))
}

async fn connect_seat_bus(cfg: &Config, seats: &[Seat]) -> anyhow::Result<Bus> {
    hgl_ai_bus::privilege::check_bridge(cfg)?;
    let mut bus = Bus::connect(cfg).await?;
    let serves_headless = if seats.is_empty() {
        cfg.default_bridge_seats().any(|s| s.headless)
    } else {
        seats
            .iter()
            .filter_map(|n| cfg.seat(n.as_str()))
            .any(|s| s.headless)
    };
    if serves_headless {
        let path = cfg.controller.credential_file.as_deref().ok_or_else(|| {
            anyhow::anyhow!(
                "headless controller seat requires an isolated NKey credential in [controller] credential_file"
            )
        })?;
        let expanded = hgl_ai_config::expand(path)?;
        let hub_cred_path = std::env::var_os("HGL_AI_HUB_CREDENTIAL")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| {
                let p = cfg.hub.token_file.trim();
                (!p.is_empty())
                    .then(|| hgl_ai_config::expand(p).ok())
                    .flatten()
            });
        if let Some(hub_path) = hub_cred_path {
            let same = match (
                std::fs::canonicalize(&expanded),
                std::fs::canonicalize(&hub_path),
            ) {
                (Ok(a), Ok(b)) => a == b,
                _ => expanded == hub_path,
            };
            anyhow::ensure!(
                !same,
                "controller.credential_file must be isolated from the bridge's hub credential"
            );
        }
        let cred = hgl_ai_bus::read_credential(&expanded)?;
        bus = bus
            .with_release_credential(&cfg.hub.url, cred)
            .await?
            .with_release_predecessor(&expanded)?;
        for row in cfg
            .seats
            .iter()
            .filter(|s| s.headless && (seats.is_empty() || seats.contains(&s.name)))
        {
            if let Some(used) = bus.release_pin_used(&row.name).await? {
                tracing::info!(target: "hgl_ai_bus::inbox", seat=%row.name, used, "previous release key at startup");
            }
        }
    }
    Ok(bus)
}

fn build_bridge(
    ctx: &Ctx,
    cfg: &Config,
    bus: Bus,
    require_seatbelt: bool,
    importer: Option<Arc<dyn hgl_ai_roles::ReviewImporter>>,
) -> anyhow::Result<Arc<Bridge<Bus>>> {
    let trees = Trees::new(cfg, Git::default())?;
    let lookup = Arc::new(GhTitle::new(cfg));
    let cleanup = Arc::new(super::tree::GhClosed::new(cfg, GhLaunch::Unattended));
    let deps = Deps {
        closed: cleanup.clone(),
        pr: cleanup,
        title: lookup.clone(),
        pulls: lookup.clone(),
        ready: lookup,
    };
    let mut opts = Options::from_config(cfg);
    opts.require_seatbelt = require_seatbelt || importer.is_some();
    opts.config_path = Some(ctx.config_path()?);
    Ok(Bridge::new(
        cfg.clone(),
        bus,
        Roles::with_publishers(
            trees,
            deps,
            importer,
            Some(hgl_ai_roles::NotePublishers {
                resolve_thread: |cfg, path, seat, request| {
                    Box::pin(resolve_thread(cfg, path, seat, request))
                },
                owner_approval: |cfg, note| {
                    Box::pin(async move {
                        let settings = hgl_ai_gh::Settings::for_task_reads(cfg).ok()?;
                        let gh = hgl_ai_gh::exec::GhCli::no_github();
                        let forge =
                            hgl_ai_gh::forge::for_repo(&gh, &settings, note.repo.as_deref()?)
                                .ok()?;
                        hgl_ai_gh::gate::receipt_owner_approval(&forge, &settings, note).await
                    })
                },
                assign: super::note::bridge_assignment,
                stage_review: |seat, request| Box::pin(super::gh::stage_review(seat, request)),
                route_review: |g, note| {
                    hgl_ai_gh::routing::redirect(g, note, &[]).map_err(|e| e.to_string())
                },
            }),
            Some(Arc::new(super::land::LandGuard(cfg.clone()))),
        ),
        Arc::new(Statvfs),
        opts,
    ))
}

/// The turn never selects the writer, the forge profile or the hub.
async fn resolve_thread(
    cfg: &Config,
    path: &std::path::Path,
    seat: &Seat,
    request: hgl_ai_proto::review_thread::Resolve,
) -> Result<hgl_ai_proto::review_thread::Outcome, String> {
    use hgl_ai_bus::privilege::{Privilege, writer_credential};
    use hgl_ai_proto::review_thread::Outcome;

    let credential = writer_credential(cfg, path, Privilege::Controller)
        .map_err(|_| "thread resolution requires an isolated controller credential")?;
    if credential.seat() != Some(seat) {
        return Ok(Outcome::Forbidden);
    }
    let settings =
        hgl_ai_gh::Settings::from_config(cfg).map_err(|_| "invalid bridge forge configuration")?;
    let bus = Bus::connect_configured(cfg, Some(credential))
        .await
        .map_err(|_| "could not connect to the hub as controller")?;
    hgl_ai_gh::thread_resolve::dispatch(&settings, &bus, seat, request)
        .await
        .map_err(hgl_ai_bridge::note_send::refusal)
}

const CONFIG_POLL: Duration = Duration::from_millis(500);

fn launchd_journal() -> PathBuf {
    daemon_pair::journal_path(Service::Bridge)
}

fn retired_launchd_slot(slot: Slot, journal: &Path) -> bool {
    let selection = std::fs::read_to_string(journal).ok();
    daemon_pair::retired(slot, selection.as_deref())
}

/// The installer compares this PID with the job launchd started.
fn write_launchd_ready(path: &Path) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("--ready-file has no parent directory"))?;
    std::fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    writeln!(file, "{}", std::process::id())?;
    file.persist(path)?;
    Ok(())
}

// Provision only in the confined service domain. Same-uid turns must
// transition out of that domain on exec (see install-profiles).
#[cfg(target_os = "linux")]
fn service_signer(bus: Bus) -> anyhow::Result<Bus> {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let Some(path) = std::env::var_os("HGL_AI_BRIDGE_SIGNER_FILE") else {
        return Ok(bus);
    };
    let path = PathBuf::from(path);
    anyhow::ensure!(
        path.is_absolute(),
        "bridge signing credential must be absolute"
    );
    // SAFETY: PR_SET_DUMPABLE takes an integer flag and no pointers.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)?;
    let meta = file.metadata()?;
    anyhow::ensure!(
        meta.is_file() && meta.uid() == 0 && meta.mode() & 0o037 == 0 && meta.len() <= 128,
        "expected a protected root-owned bridge signing credential"
    );
    // Refuse the usual shared-uid setup unless the exec transition
    // actually hides this file. Also rehearse from a real turn before
    // enabling deployment. An individual probe cannot certify host policy.
    let denied = std::process::Command::new("/usr/bin/test")
        .env_clear()
        .args(["!", "-r"])
        .arg(&path)
        .status()?
        .success();
    let current = std::fs::symlink_metadata(&path)?;
    anyhow::ensure!(
        denied && current.dev() == meta.dev() && current.ino() == meta.ino(),
        "bridge signing credential must be isolated from child processes"
    );
    let mut seed = String::new();
    file.take(129).read_to_string(&mut seed)?;
    Ok(bus.with_bridge_signer(seed.trim())?)
}

async fn serve_seats(
    ctx: &Ctx,
    a: RunArgs,
    mut notify_socket: Option<OsString>,
) -> anyhow::Result<i32> {
    let is_daemon = a.daemon
        || a.systemd_notify
        || a.launchd_slot.is_some()
        || a.require_seatbelt
        || a.record_sign_in;
    let legacy_launchd = cfg!(target_os = "macos") && a.record_sign_in && a.launchd_slot.is_none();
    let legacy_retired = || legacy_launchd && retired_launchd_slot(Slot::A, &launchd_journal());
    let config_path = ctx.config_path()?;
    // Catch SIGHUP before readiness so the installer can immediately ask us to drain.
    let mut hup = BridgeHup {
        signal: open_hup()?,
        launchd: a.launchd_slot.map(|slot| (slot, launchd_journal())),
    };
    let mut replaced = hgl_ai_bus::upgrade::watch_binary();
    // A systemd slot hands over to the other slot when the binary is replaced
    // (hgl-ai#176, hgl-ai#1136); any other bridge drains and restarts in place.
    let mut successor = if a.systemd_notify {
        let sys = super::server::real_system(ctx)?;
        #[cfg(target_os = "linux")]
        hgl_ai_install::service::standby::serve(&sys, hgl_ai_install::service::Service::Bridge);
        let pid = std::process::id();
        let start: Successor = Box::new(move || {
            hgl_ai_install::service::hand_over_bridge(&sys, pid).map_err(Into::into)
        });
        Some(start)
    } else {
        None
    };
    let mut ready_file = a.ready_file;
    let mut logged_idle = false;
    loop {
        let config_id = hgl_ai_bus::upgrade::BinaryId::of(&config_path).ok();
        let cfg = ctx.load_config()?;
        super::client::require_legacy_mode(&cfg)?;
        let bus = connect_seat_bus(&cfg, &a.seats).await?;
        #[cfg(target_os = "linux")]
        let bus = if a.systemd_notify {
            service_signer(bus)?
        } else {
            bus
        };
        let importer = review_recipe::Publisher::connect(&cfg, &bus).await?;
        let bridge = build_bridge(ctx, &cfg, bus, a.require_seatbelt, importer)?;
        let seats = bridge.select(&a.seats)?;
        let sign_in_system = if a.record_sign_in {
            let sys = super::server::real_system(ctx)?;
            if let Err(e) =
                hgl_ai_install::doctor::record_bridge_sign_in(&sys, &seats, &cfg, a.launchd_slot)
            {
                tracing::warn!(error = %e, "cannot record bridge sign-in for doctor");
            }
            Some(sys)
        } else {
            None
        };
        if let Some(socket) = notify_socket.take() {
            // The manager can hand over only after the replacement has a hub
            // connection and has installed its signal handlers.
            notify_ready(&socket)?;
        }
        if let Some(path) = ready_file.take() {
            cfg.data_dir()?;
            write_launchd_ready(&path)?;
        }
        let empty = seats.is_empty() && !cfg.node_policy().main_node;
        if is_daemon && empty {
            if !logged_idle {
                tracing::warn!("no seats configured; waiting for seats to be added");
                logged_idle = true;
            }
            let only = a.seats.clone();
            match bridge
                .idle_until(wait_for_seats(
                    &config_path,
                    config_id,
                    CONFIG_POLL,
                    || !a.systemd_notify && a.launchd_slot.is_none() && !legacy_retired(),
                    |path| config_has_work(path, &only, hgl_ai_bus::privilege::check_bridge),
                    &mut hup,
                    &mut replaced,
                    shutdown_signal(),
                    &mut successor,
                ))
                .await?
            {
                IdleOutcome::Reload => continue,
                IdleOutcome::Exit(code) => return Ok(code),
            }
        }
        let timeout = a.handover_timeout.unwrap_or_else(|| cfg.turn_timeout());
        // A pre-A/B LaunchDaemon is still restarted by launchd after a drain.
        let (control, restart) = spawn_control(timeout, hup, replaced, successor, legacy_launchd);
        if let Some(sys) = sign_in_system {
            let (updates, reloaded) = watch::channel(Vec::new());
            let (result, ()) = tokio::join!(
                bridge.run_reloading(&a.seats, control, config_id, Some(updates)),
                observe_reloaded_sign_in(sys, cfg, a.launchd_slot, reloaded),
            );
            result?;
        } else {
            bridge
                .run_reloading(&a.seats, control, config_id, None)
                .await?;
        }
        return Ok(if legacy_retired() {
            EXIT_OK
        } else {
            exit_code(&restart)
        });
    }
}

async fn observe_reloaded_sign_in(
    sys: RealSystem,
    cfg: Config,
    slot: Option<Slot>,
    mut reloaded: watch::Receiver<Vec<SeatConfig>>,
) {
    let sys = Arc::new(sys);
    let cfg = Arc::new(cfg);
    while reloaded.changed().await.is_ok() {
        let seats = reloaded.borrow_and_update().clone();
        let sys = Arc::clone(&sys);
        let cfg = Arc::clone(&cfg);
        match tokio::task::spawn_blocking(move || {
            hgl_ai_install::doctor::refresh_bridge_sign_in(&*sys, &seats, &cfg, slot)
                .map_err(Box::new)
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "cannot refresh bridge sign-in for doctor"),
            Err(error) => tracing::warn!(%error, "bridge sign-in observation task failed"),
        }
    }
}

fn config_has_work(
    path: &std::path::Path,
    only: &[Seat],
    check: impl FnOnce(&Config) -> hgl_ai_bus::Result<()>,
) -> std::result::Result<bool, String> {
    let cfg = Config::load(path).map_err(|e| e.to_string())?;
    check(&cfg).map_err(|e| e.to_string())?;
    super::client::require_legacy_mode(&cfg).map_err(|e| e.to_string())?;
    if cfg.node_policy().main_node {
        return Ok(true);
    }
    if only.is_empty() {
        return Ok(cfg.default_bridge_seats().next().is_some());
    }
    Ok(only.iter().all(|n| cfg.seat(n.as_str()).is_some()))
}

/// [`EXIT_RESTART`](hgl_ai_bus::upgrade::EXIT_RESTART) once `restart` is set: the
/// service manager starts the replaced binary.
fn exit_code(restart: &AtomicBool) -> i32 {
    if restart.load(Ordering::SeqCst) {
        hgl_ai_bus::upgrade::EXIT_RESTART
    } else {
        EXIT_OK
    }
}

/// Turns true on SIGTERM or SIGINT, or once the binary is replaced; the flag says which
/// (a restart for the new binary).
fn stop_on_signal_or_upgrade() -> (watch::Receiver<bool>, Arc<AtomicBool>) {
    let (tx, rx) = watch::channel(false);
    let restart = Arc::new(AtomicBool::new(false));
    let flag = restart.clone();
    let mut replaced = hgl_ai_bus::upgrade::watch_binary();
    tokio::spawn(async move {
        tokio::select! {
            () = shutdown_signal() => {}
            () = hgl_ai_bus::upgrade::fired(&mut replaced) => flag.store(true, Ordering::SeqCst),
        }
        tx.send_replace(true);
    });
    (rx, restart)
}

#[cfg(not(target_os = "linux"))]
pub(super) fn notify_ready(_: &std::ffi::OsStr) -> std::io::Result<()> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

#[cfg(target_os = "linux")]
pub(super) fn notify_ready(socket: &std::ffi::OsStr) -> std::io::Result<()> {
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};

    let client = UnixDatagram::unbound()?;
    if let Some(name) = socket.as_bytes().strip_prefix(b"@") {
        client.send_to_addr(b"READY=1", &SocketAddr::from_abstract_name(name)?)?;
    } else {
        client.send_to(b"READY=1", socket)?;
    }
    Ok(())
}

/// Starts a replacement bridge in the other service unit, which then hands this one's
/// seats over to it (hgl-ai#176). Blocking.
type Successor = Box<dyn FnOnce() -> anyhow::Result<()> + Send>;

#[cfg(unix)]
type HupSignal = tokio::signal::unix::Signal;
#[cfg(not(unix))]
type HupSignal = ();

fn open_hup() -> std::io::Result<HupSignal> {
    #[cfg(unix)]
    {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
    }
    #[cfg(not(unix))]
    {
        Ok(())
    }
}

async fn recv_hup(hup: &mut HupSignal) {
    #[cfg(unix)]
    {
        hup.recv().await;
    }
    #[cfg(not(unix))]
    {
        let _ = hup;
        std::future::pending::<()>().await;
    }
}

trait HupSource: Send {
    fn recv(&mut self) -> impl Future<Output = ()> + Send;
}

impl HupSource for HupSignal {
    async fn recv(&mut self) {
        recv_hup(self).await;
    }
}

struct BridgeHup<S> {
    signal: S,
    launchd: Option<(Slot, PathBuf)>,
}

impl<S: HupSource> HupSource for BridgeHup<S> {
    async fn recv(&mut self) {
        loop {
            HupSource::recv(&mut self.signal).await;
            if self
                .launchd
                .as_ref()
                .is_none_or(|(slot, journal)| retired_launchd_slot(*slot, journal))
            {
                return;
            }
            tracing::info!("ignoring SIGHUP without a selected replacement bridge");
        }
    }
}

/// Take a SIGHUP that has already arrived, without waiting for one.
async fn absorb_hup(hup: &mut impl HupSource) {
    tokio::select! {
        biased;
        () = hup.recv() => {}
        () = std::future::ready(()) => {}
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdleOutcome {
    Reload,
    Exit(i32),
}

/// Wait until seats are configured (config file change or, outside systemd A/B handover,
/// SIGHUP), or until a stop, handover or binary upgrade ends the idle daemon.
#[allow(clippy::too_many_arguments)]
async fn wait_for_seats(
    config_path: &std::path::Path,
    mut last_id: Option<hgl_ai_bus::upgrade::BinaryId>,
    poll_every: Duration,
    hup_reloads: impl Fn() -> bool,
    mut load_has_work: impl FnMut(&std::path::Path) -> std::result::Result<bool, String>,
    hup: &mut impl HupSource,
    replaced: &mut watch::Receiver<bool>,
    shutdown: impl Future<Output = ()>,
    successor: &mut Option<Successor>,
) -> IdleOutcome {
    enum Event {
        Shutdown,
        Replaced,
        Hup,
        Poll,
    }

    let mut poll = tokio::time::interval(poll_every);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    poll.tick().await;
    let replaced_fut = hgl_ai_bus::upgrade::fired(replaced);
    tokio::pin!(replaced_fut);
    tokio::pin!(shutdown);
    loop {
        let now = hgl_ai_bus::upgrade::BinaryId::of(config_path).ok();
        if now != last_id {
            last_id = now;
            match load_has_work(config_path) {
                Ok(true) => {
                    // A SIGHUP already here asked for this reload; left pending it would
                    // drain the reloaded bridge (hgl-ai#1591). A later one is a handover.
                    if hup_reloads() {
                        absorb_hup(hup).await;
                    }
                    return IdleOutcome::Reload;
                }
                Ok(false) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "ignoring invalid configuration while idle");
                }
            }
        }
        let event = {
            let hup_fut = hup.recv();
            tokio::pin!(hup_fut);
            tokio::select! {
                () = &mut shutdown => Event::Shutdown,
                () = &mut replaced_fut => Event::Replaced,
                () = &mut hup_fut => Event::Hup,
                _ = poll.tick() => Event::Poll,
            }
        };
        match event {
            Event::Shutdown => return IdleOutcome::Exit(EXIT_OK),
            Event::Replaced => {
                if !hand_over_successor(successor.take()).await {
                    return IdleOutcome::Exit(hgl_ai_bus::upgrade::EXIT_RESTART);
                }
                let hup_exit = hup.recv();
                tokio::select! {
                    () = &mut shutdown => {}
                    () = hup_exit => {}
                }
                return IdleOutcome::Exit(EXIT_OK);
            }
            Event::Hup => {
                if !hup_reloads() {
                    return IdleOutcome::Exit(EXIT_OK);
                }
                last_id = hgl_ai_bus::upgrade::BinaryId::of(config_path).ok();
                match load_has_work(config_path) {
                    Ok(true) => return IdleOutcome::Reload,
                    Ok(false) => {
                        tracing::info!("received SIGHUP while idle; still no seats configured");
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "received SIGHUP while idle, but configuration is invalid");
                    }
                }
            }
            Event::Poll => {}
        }
    }
}

async fn hand_over_successor(successor: Option<Successor>) -> bool {
    match successor {
        None => false,
        Some(start) => match tokio::task::spawn_blocking(start).await {
            Ok(Ok(())) => true,
            Ok(Err(e)) => {
                tracing::warn!("starting the replacement bridge: {e:#}; restarting in place");
                false
            }
            Err(e) => {
                tracing::warn!("starting the replacement bridge: {e}; restarting in place");
                false
            }
        },
    }
}

/// The bridge's run state from its signals and its binary; the flag is set when the
/// bridge should exit for the service manager to start the new binary.
fn spawn_control(
    timeout: Duration,
    mut hup: impl HupSource + 'static,
    mut replaced: watch::Receiver<bool>,
    successor: Option<Successor>,
    restart_on_hup: bool,
) -> (watch::Receiver<RunState>, Arc<AtomicBool>) {
    let (tx, rx) = watch::channel(RunState::Serving);
    let restart = Arc::new(AtomicBool::new(false));
    tokio::spawn(control(
        tx,
        restart.clone(),
        timeout,
        shutdown_signal(),
        async move { hup.recv().await },
        async move { hgl_ai_bus::upgrade::fired(&mut replaced).await },
        successor,
        restart_on_hup,
    ));
    (rx, restart)
}

/// SIGHUP (an install's handover) or a replaced binary drains the seats; a replaced
/// binary first asks `successor` to start the new one beside this bridge. Without one,
/// or when it fails, `restart` is set: the service manager starts the new binary once
/// this bridge exits. SIGTERM or SIGINT then stops the running turns within the grace.
#[allow(clippy::too_many_arguments)]
async fn control(
    tx: watch::Sender<RunState>,
    restart: Arc<AtomicBool>,
    timeout: Duration,
    shutdown: impl Future<Output = ()>,
    hup: impl Future<Output = ()>,
    replaced: impl Future<Output = ()>,
    successor: Option<Successor>,
    restart_on_hup: bool,
) {
    let drain = |why: &str| {
        let now = Instant::now();
        let deadline = now.checked_add(timeout).unwrap_or(now);
        tx.send_replace(RunState::Handover(deadline));
        tracing::info!(?timeout, "{why}; draining seats");
    };
    tokio::pin!(shutdown);
    tokio::select! {
        () = &mut shutdown => {}
        () = hup => {
            restart.store(restart_on_hup, Ordering::SeqCst);
            drain("handover requested");
            shutdown.as_mut().await;
        }
        () = replaced => {
            let handed = hand_over_successor(successor).await;
            restart.store(!handed, Ordering::SeqCst);
            drain("the binary was replaced");
            shutdown.as_mut().await;
        }
    }
    // Stopped by the service manager: cancel any restart request.
    restart.store(false, Ordering::SeqCst);
    tracing::info!("stopping: finishing running turns within the grace");
    tx.send_replace(RunState::Shutdown);
}

pub(super) async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// How long a new task tree waits for its issue's title before the note's line names it.
const TITLE_TIMEOUT: Duration = Duration::from_secs(30);

/// An issue's title from the forge on [`GhCli`]: bounded by [`TITLE_TIMEOUT`],
/// no prompt, and `[github] token_file` as every other `gh` call. Called on a blocking
/// thread of the bridge's runtime.
pub struct GhTitle {
    gh: std::result::Result<GhCli, String>,
    settings: std::result::Result<Settings, String>,
    rt: tokio::runtime::Handle,
}

impl GhTitle {
    /// On the current runtime. A token file that cannot be read fails each lookup, with
    /// its reason, rather than the bridge.
    pub fn new(cfg: &Config) -> Self {
        let cli = GhCli {
            timeout: TITLE_TIMEOUT,
            ..GhCli::default()
        };
        let gh = match &cfg.github.token_file {
            Some(p) => hgl_ai_config::expand(p)
                .map_err(|e| e.to_string())
                .and_then(|p| cli.with_token_file(&p).map_err(|e| e.to_string())),
            None => Ok(cli),
        };
        GhTitle {
            gh,
            settings: Settings::for_task_reads(cfg).map_err(|e| e.to_string()),
            rt: tokio::runtime::Handle::current(),
        }
    }

    /// The forge serving `repo`, on this lookup's `gh`.
    fn lookup<T>(
        &self,
        repo: &str,
        f: impl AsyncFnOnce(&forge::Adapter<'_, GhCli>, &str) -> std::result::Result<T, String>,
    ) -> std::result::Result<T, String> {
        let settings = self.settings.as_ref().map_err(Clone::clone)?;
        // A repository another forge serves is read through that forge's port with its own
        // credential: GitHub's token file and sign-in play no part, and `gh` is never run
        // for it (hgl-ai#1262, #1220).
        let no_github = GhCli::no_github();
        let gh = if settings.github_serves(repo) {
            self.gh.as_ref().map_err(Clone::clone)?
        } else {
            &no_github
        };
        let forge = forge::for_repo(gh, settings, repo).map_err(|e| e.to_string())?;
        self.rt.block_on(f(&forge, settings.owner_for(repo)))
    }
}

impl IssueTitle for GhTitle {
    fn issue_title(&self, repo: &str, issue: u64) -> std::result::Result<String, String> {
        self.lookup(repo, async |forge, _| issue_title(forge, repo, issue).await)
    }
}

impl hgl_ai_roles::TaskPulls for GhTitle {
    fn branch_merged(
        &self,
        trees: &Trees,
        repo: &str,
        base: &str,
        branch: &str,
    ) -> std::result::Result<bool, String> {
        trees
            .branch_merged(repo, base, branch, || {
                self.lookup(repo, async |forge, owner| {
                    merged_branch(forge, owner, repo, base, branch).await
                })
                .map_err(hgl_ai_tree::TreeError::Invalid)
            })
            .map_err(|e| e.to_string())
    }

    fn task_branch_head(
        &self,
        repo: &str,
        issue: u64,
        branch: &str,
    ) -> std::result::Result<Option<String>, String> {
        self.lookup(repo, async |forge, owner| {
            task_branch_head(forge, owner, repo, issue, branch).await
        })
    }

    fn task_pr(
        &self,
        repo: &str,
        issue: u64,
    ) -> std::result::Result<Option<(String, String)>, String> {
        self.lookup(repo, async |forge, owner| {
            task_pr(forge, owner, repo, issue).await
        })
    }

    fn open_branch_head(
        &self,
        repo: &str,
        branch: &str,
    ) -> std::result::Result<Option<String>, String> {
        self.lookup(repo, async |forge, owner| {
            branch_pr_head(forge, owner, repo, branch, BranchPulls::Open, None).await
        })
    }
}

impl hgl_ai_roles::ReadyLookup for GhTitle {
    fn posted_ready(
        &self,
        repo: &str,
        branch: &str,
        head: &str,
        seat: &str,
    ) -> std::result::Result<Option<PostedReady>, String> {
        let authors = self
            .settings
            .as_ref()
            .map_err(Clone::clone)?
            .note_authors
            .clone();
        self.lookup(repo, async move |forge, owner| {
            Ok(
                posted_ready(forge, owner, &authors, repo, branch, head, seat)
                    .await?
                    .map(|(pr, head)| PostedReady { pr, head }),
            )
        })
    }
}

/// Head branch and commit of the open same-repository PR that `issue` names, `None` when it
/// is no PR, not open, or from another repository. An error names the step that failed and
/// why, for the prep-failed note (hgl-ai#1215).
async fn task_pr(
    forge: &impl Forge,
    owner: &str,
    repo: &str,
    issue: u64,
) -> std::result::Result<Option<(String, String)>, String> {
    let record = forge
        .issue(repo, issue)
        .await
        .map_err(|e| format!("issue lookup: {e}"))?
        .ok_or("issue lookup: no such issue")?;
    if !record.is_pull_request {
        return Ok(None);
    }
    let pr = forge
        .pull_source(repo, issue)
        .await
        .map_err(|e| format!("PR lookup: {e}"))?;
    if pr.state != "open" {
        return Ok(None);
    }
    // Absence only for a verified other source; an unreadable source is an error.
    let source = pr
        .head_repo
        .as_deref()
        .ok_or("PR source: the forge does not report the head repository")?;
    if !source.eq_ignore_ascii_case(&format!("{owner}/{repo}")) {
        return Ok(None);
    }
    hgl_ai_proto::check_branch(&pr.branch)
        .map_err(|e| format!("PR source: invalid head branch: {e}"))?;
    hgl_ai_proto::check_head(&pr.head).map_err(|e| format!("PR source: invalid head: {e}"))?;
    Ok(Some((pr.branch, pr.head)))
}

/// Read the issue title from the forge during task startup.
pub async fn issue_title(
    forge: &impl Forge,
    repo: &str,
    issue: u64,
) -> std::result::Result<String, String> {
    forge
        .issue(repo, issue)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("issue {issue}: not found"))?
        .title
        .ok_or_else(|| format!("issue {issue}: no title"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kill_child_requires_the_process_identity_and_a_reason() {
        use clap::Parser as _;
        let args = [
            "hgl-ai",
            "bridge",
            "kill-child",
            "--seat",
            "controller",
            "--turn",
            "20261226T051100Z-test-controller-3-1",
            "--pid",
            "42",
            "--start",
            "73",
        ];
        assert!(crate::Cli::try_parse_from(args).is_err());
        let parsed =
            crate::Cli::try_parse_from(args.into_iter().chain(["--reason", "stuck"])).unwrap();
        let crate::Command::Bridge(Args {
            cmd:
                Cmd::KillChild {
                    seat,
                    pid,
                    start,
                    reason,
                    ..
                },
        }) = parsed.command
        else {
            panic!("wrong command")
        };
        assert_eq!(
            (seat.as_str(), pid, start, reason.as_str()),
            ("controller", 42, 73, "stuck")
        );
    }

    #[test]
    fn launchd_readiness_replaces_the_pid_file_and_checks_retirement() {
        let dir = tempfile::tempdir().unwrap();
        let ready = dir.path().join("data/bridge-b.ready");
        write_launchd_ready(&ready).unwrap();
        std::fs::write(&ready, "stale\n").unwrap();
        write_launchd_ready(&ready).unwrap();
        assert_eq!(
            std::fs::read_to_string(ready).unwrap(),
            format!("{}\n", std::process::id())
        );

        let journal = dir.path().join("bridge.slot");
        assert!(!retired_launchd_slot(Slot::A, &journal));
        std::fs::write(&journal, "start b\n").unwrap();
        assert!(!retired_launchd_slot(Slot::A, &journal));
        assert!(!retired_launchd_slot(Slot::B, &journal));
        std::fs::write(&journal, "switch b\n").unwrap();
        assert!(retired_launchd_slot(Slot::A, &journal));
        assert!(!retired_launchd_slot(Slot::B, &journal));
    }

    #[tokio::test]
    async fn bridge_task_reads_load_with_invalid_coordinator_syntax() {
        let mut cfg = Config::new("worker");
        cfg.github.coord_seat = "bad seat".into();
        cfg.github.repos = vec!["demo".into()];
        cfg.github.review_pools.insert(
            "demo".into(),
            hgl_ai_config::ReviewPool {
                seats: vec![Seat::new("reviewer").unwrap()],
                ..Default::default()
            },
        );
        assert!(cfg.github.routes_notes("demo"));
        assert!(Settings::from_config(&cfg).is_err());
        let reads = GhTitle::new(&cfg).settings.unwrap();
        assert!(reads.review_pools.is_empty());
        assert_eq!(reads.owner_for("demo"), cfg.github.owner);
    }

    #[tokio::test(start_paused = true)]
    async fn launchd_hup_waits_for_the_replacement_to_be_selected() {
        use std::{future::poll_fn, task::Poll};

        let dir = tempfile::tempdir().unwrap();
        let journal = dir.path().join("bridge.slot");
        let (send, signal) = tokio::sync::mpsc::unbounded_channel();
        let mut hup = BridgeHup {
            signal,
            launchd: Some((Slot::A, journal.clone())),
        };
        let next = hup.recv();
        tokio::pin!(next);
        std::fs::write(&journal, "start b\n").unwrap();
        send.send(()).unwrap();
        assert!(
            poll_fn(|cx| Poll::Ready(next.as_mut().poll(cx)))
                .await
                .is_pending()
        );

        std::fs::write(&journal, "switch b\n").unwrap();
        send.send(()).unwrap();
        assert!(
            poll_fn(|cx| Poll::Ready(next.as_mut().poll(cx)))
                .await
                .is_ready()
        );
    }

    /// One run of [`control`]: its triggers, the run states it sends and the restart flag.
    struct Control {
        state: watch::Receiver<RunState>,
        restart: Arc<AtomicBool>,
        replace: tokio::sync::oneshot::Sender<()>,
        hup: tokio::sync::oneshot::Sender<()>,
        term: tokio::sync::oneshot::Sender<()>,
        task: tokio::task::JoinHandle<()>,
    }

    fn control_with(successor: Option<Successor>, restart_on_hup: bool) -> Control {
        let (tx, state) = watch::channel(RunState::Serving);
        let restart = Arc::new(AtomicBool::new(false));
        let (replace, replaced) = tokio::sync::oneshot::channel::<()>();
        let (hup, signaled) = tokio::sync::oneshot::channel::<()>();
        let (term, termed) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(control(
            tx,
            restart.clone(),
            Duration::from_secs(3600),
            async move {
                let _ = termed.await;
            },
            async move {
                let _ = signaled.await;
            },
            async move {
                let _ = replaced.await;
            },
            successor,
            restart_on_hup,
        ));
        Control {
            state,
            restart,
            replace,
            hup,
            term,
            task,
        }
    }

    /// hgl-ai#1136: a replaced binary starts the successor slot, then drains the seats
    /// as SIGHUP does, and the bridge exits 0 (the successor serves). Without a
    /// successor, or when it cannot start, it drains and exits 75 for a restart; a
    /// SIGTERM while draining is the service manager's stop, not a restart.
    #[tokio::test(start_paused = true)]
    async fn a_replaced_binary_hands_over_or_restarts() {
        for (successor, handed) in [
            (Some(Ok(())), true),
            (Some(Err("unit busy")), false),
            (None, false),
        ] {
            let started = Arc::new(AtomicBool::new(false));
            let flag = started.clone();
            let start = successor.map(|r: Result<(), &str>| -> Successor {
                Box::new(move || {
                    flag.store(true, Ordering::SeqCst);
                    r.map_err(anyhow::Error::msg)
                })
            });
            let tried = start.is_some();
            let mut c = control_with(start, false);
            assert_eq!(*c.state.borrow(), RunState::Serving);
            c.replace.send(()).unwrap();
            c.state
                .wait_for(|s| matches!(s, RunState::Handover(_)))
                .await
                .unwrap();
            assert_eq!(started.load(Ordering::SeqCst), tried);
            assert_eq!(c.restart.load(Ordering::SeqCst), !handed);
            assert_eq!(exit_code(&c.restart) == EXIT_OK, handed);
            c.term.send(()).unwrap();
            c.task.await.unwrap();
            assert_eq!(*c.state.borrow(), RunState::Shutdown);
            assert!(!c.restart.load(Ordering::SeqCst));
        }
    }

    /// A SIGTERM before any replacement stops the turns and is no restart.
    #[tokio::test(start_paused = true)]
    async fn a_stop_is_no_restart() {
        let c = control_with(None, false);
        c.term.send(()).unwrap();
        c.task.await.unwrap();
        assert_eq!(*c.state.borrow(), RunState::Shutdown);
        assert_eq!(exit_code(&c.restart), EXIT_OK);
        drop(c.replace);
    }

    #[tokio::test(start_paused = true)]
    async fn hup_restarts_a_legacy_launchd_bridge_but_retires_a_handover_slot() {
        for (legacy, expected) in [(true, hgl_ai_bus::upgrade::EXIT_RESTART), (false, EXIT_OK)] {
            let mut c = control_with(None, legacy);
            c.hup.send(()).unwrap();
            c.state
                .wait_for(|s| matches!(s, RunState::Handover(_)))
                .await
                .unwrap();
            assert_eq!(exit_code(&c.restart), expected);
            c.term.send(()).unwrap();
            c.task.await.unwrap();
            assert_eq!(exit_code(&c.restart), EXIT_OK);
        }
    }

    /// The GitHub provider for `owner/repo` on `gh`.
    #[cfg(feature = "integration-tests")]
    fn forge_of<'a>(gh: &'a GhCli, owner: &str, repo: &str) -> forge::Adapter<'a, GhCli> {
        forge::for_resolved(
            Some(gh),
            forge::ResolvedRepo::new(
                repo,
                forge::ForgeProvider::Github,
                owner,
                "https://github.com",
                "https://api.github.com",
                format!("https://github.com/{owner}/{repo}.git"),
            ),
            forge::RoleCredential::default(),
        )
        .unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn announces_readiness_to_the_systemd_socket() {
        use std::os::linux::net::SocketAddrExt;
        use std::os::unix::net::{SocketAddr, UnixDatagram};

        let name = format!("hgl-bridge-ready-test-{}", std::process::id());
        let server =
            UnixDatagram::bind_addr(&SocketAddr::from_abstract_name(name.as_bytes()).unwrap())
                .unwrap();
        server
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        notify_ready(std::ffi::OsStr::new(&format!("@{name}"))).unwrap();
        let mut msg = [0; 16];
        let len = server.recv(&mut msg).unwrap();
        assert_eq!(&msg[..len], b"READY=1");
    }

    /// A fake `gh` in `dir` that records its arguments and environment, then runs `body`.
    #[cfg(feature = "integration-tests")]
    fn fake_gh(dir: &std::path::Path, body: &str) -> GhCli {
        use std::os::unix::fs::PermissionsExt as _;
        let p = dir.join("gh");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{d}/args'\n\
             printf 'prompt=%s token=%s\\n' \"$GH_PROMPT_DISABLED\" \"$GH_TOKEN\" > '{d}/env'\n{body}\n",
            d = dir.display()
        );
        // Written by another process: a fork of a parallel test can hold a write descriptor
        // of a file this process wrote, and exec'ing it then fails "Text file busy".
        let draft = dir.join("gh.draft");
        std::fs::write(&draft, script).unwrap();
        std::fs::set_permissions(&draft, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_file(&p);
        let cp = std::process::Command::new("cp")
            .arg("-p")
            .arg(&draft)
            .arg(&p)
            .status()
            .unwrap();
        assert!(cp.success());
        GhCli {
            program: p.display().to_string(),
            timeout: Duration::from_secs(10),
            token: Some("t0k".into()),
            ..GhCli::default()
        }
    }

    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn merged_branch_lookup_fails_closed_and_redacts_errors() {
        let d = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            d.path(),
            r#"echo '[{"number":5,"merged_at":"2026-01-01T00:00:00Z","head":{"ref":"codex/q328-old","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","repo":{"full_name":"o/r"}}}]'"#,
        );
        assert!(
            merged_branch(&forge_of(&gh, "o", "r"), "o", "r", "main", "codex/q328-old")
                .await
                .unwrap()
        );
        let args = std::fs::read_to_string(d.path().join("args")).unwrap();
        assert!(
            args.contains("repos/o/r/pulls?head=o%3Acodex%2Fq328-old&state=closed&per_page=100\n")
        );
        assert!(!args.contains("-X"));
        let closed = fake_gh(d.path(), r#"echo '[{"number":5,"merged_at":null}]'"#);
        assert!(
            !merged_branch(
                &forge_of(&closed, "o", "r"),
                "o",
                "r",
                "main",
                "codex/q328-old"
            )
            .await
            .unwrap()
        );
        let missing = fake_gh(d.path(), r#"echo '[{}]'"#);
        assert!(
            merged_branch(
                &forge_of(&missing, "o", "r"),
                "o",
                "r",
                "main",
                "codex/q328-old"
            )
            .await
            .is_err()
        );
        let gh = fake_gh(d.path(), "echo secret-token >&2; exit 1");
        assert!(
            !merged_branch(&forge_of(&gh, "o", "r"), "o", "r", "main", "codex/q328-old")
                .await
                .unwrap_err()
                .contains("secret-token")
        );
        let gh = fake_gh(d.path(), "echo invalid");
        assert!(
            merged_branch(&forge_of(&gh, "o", "r"), "o", "r", "main", "codex/q328-old")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn reused_branch_with_multiple_merged_prs_is_merged() {
        let d = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            d.path(),
            r#"echo '[{"number":5,"merged_at":"2026-01-01T00:00:00Z","head":{"ref":"codex/q328-old","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","repo":{"full_name":"o/r"}}},{"number":6,"merged_at":"2026-01-01T00:00:00Z","head":{"ref":"codex/q328-old","sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","repo":{"full_name":"o/r"}}}]'"#,
        );
        assert!(
            merged_branch(&forge_of(&gh, "o", "r"), "o", "r", "main", "codex/q328-old")
                .await
                .unwrap()
        );
        assert!(
            branch_pr_head(
                &forge_of(&gh, "o", "r"),
                "o",
                "r",
                "codex/q328-old",
                BranchPulls::Open,
                None
            )
            .await
            .is_err()
        );
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn task_branch_requires_the_named_open_pr_or_linked_issue() {
        let d = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            d.path(),
            r#"case "$*" in
          *graphql*) echo '{"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}}}';;
          */pulls\?*) echo '[{"number":41,"merged_at":null,"head":{"ref":"claude/spec-place-assignment","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","repo":{"full_name":"o/r"}},"body":"Part of #283."}]';;
          *) exit 1;; esac"#,
        );
        let branch = "claude/spec-place-assignment";
        assert_eq!(
            task_branch_head(&forge_of(&gh, "o", "r"), "o", "r", 283, branch)
                .await
                .unwrap(),
            Some("a".repeat(40))
        );
        assert_eq!(
            task_branch_head(&forge_of(&gh, "o", "r"), "o", "r", 41, branch)
                .await
                .unwrap(),
            Some("a".repeat(40))
        );
        assert_eq!(
            task_branch_head(&forge_of(&gh, "o", "r"), "o", "r", 999, branch)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            task_branch_head(&forge_of(&gh, "o", "r"), "o", "r", 283, "other")
                .await
                .unwrap(),
            None
        );
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn graphql_closing_reference_is_checked_against_repository() {
        let d = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            d.path(),
            r#"echo '{"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"nodes":[{"number":283,"repository":{"nameWithOwner":"o/r"}}],"pageInfo":{"hasNextPage":false}}}}}}'"#,
        );
        assert!(
            hgl_ai_gh::task_pr::pr_closes_issue(&forge_of(&gh, "o", "r"), "o", "r", 41, 283)
                .await
                .unwrap()
        );
        assert!(
            !hgl_ai_gh::task_pr::pr_closes_issue(
                &forge_of(&gh, "o", "other"),
                "o",
                "other",
                41,
                283
            )
            .await
            .unwrap()
        );
        assert!(
            !hgl_ai_gh::task_pr::pr_closes_issue(&forge_of(&gh, "o", "r"), "o", "r", 41, 284)
                .await
                .unwrap()
        );
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn task_pr_identifies_same_repository_open_pr_head() {
        let d = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            d.path(),
            r#"case "$*" in
          */issues/*) echo '{"number":41,"state":"open","pull_request":{}}';;
          */pulls/*) echo '{"number":41,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":null,"draft":false,"mergeable_state":"unknown","base":{"ref":"main"},"head":{"ref":"claude/spec-place-assignment","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","repo":{"full_name":"o/r"}}}';;
          *) exit 1;; esac"#,
        );
        assert_eq!(
            task_pr(&forge_of(&gh, "o", "r"), "o", "r", 41)
                .await
                .unwrap(),
            Some(("claude/spec-place-assignment".into(), "a".repeat(40)))
        );
        assert_eq!(
            task_pr(&forge_of(&gh, "other", "r"), "other", "r", 41)
                .await
                .unwrap(),
            None
        );
    }

    /// `gh api` answers by path, in process.
    struct Paths(Vec<(&'static str, hgl_ai_gh::exec::Output)>);

    impl hgl_ai_gh::exec::Gh for Paths {
        async fn exec(
            &self,
            args: Vec<String>,
            _: Option<Vec<u8>>,
        ) -> hgl_ai_gh::Result<hgl_ai_gh::exec::Output> {
            let path = args.last().expect("a path");
            Ok(self
                .0
                .iter()
                .find(|(p, _)| path.ends_with(p))
                .map(|(_, out)| out.clone())
                .unwrap_or_else(|| panic!("unexpected read of {path}")))
        }
    }

    fn reply(stdout: &str) -> hgl_ai_gh::exec::Output {
        hgl_ai_gh::exec::Output {
            ok: true,
            stdout: stdout.into(),
            ..Default::default()
        }
    }

    fn refusal(stderr: &str) -> hgl_ai_gh::exec::Output {
        hgl_ai_gh::exec::Output {
            ok: false,
            stderr: stderr.into(),
            ..Default::default()
        }
    }

    fn pr_issue() -> hgl_ai_gh::exec::Output {
        reply(r#"{"number":41,"state":"open","pull_request":{}}"#)
    }

    fn pr_reply(head: &str) -> hgl_ai_gh::exec::Output {
        reply(&format!(r#"{{"number":41,"state":"open","head":{head}}}"#))
    }

    async fn task_pr_over(gh: Paths) -> std::result::Result<Option<(String, String)>, String> {
        let forge = forge::for_resolved(
            Some(&gh),
            forge::ResolvedRepo::new(
                "r",
                forge::ForgeProvider::Github,
                "o",
                "https://github.com",
                "https://api.github.com",
                "https://github.com/o/r.git",
            ),
            forge::RoleCredential::default(),
        )
        .unwrap();
        task_pr(&forge, "o", "r", 41).await
    }

    /// hgl-ai#1215: the forge behind the fleet's `gh` stand-in answers `pulls/N` without
    /// `mergeable_state`, which a gate requires and a task lookup does not.
    #[tokio::test]
    async fn task_pr_reads_a_pr_the_forge_sends_without_merge_fields() {
        let sha = "a".repeat(40);
        let head = format!(r#"{{"ref":"codex/q1-x","sha":"{sha}","repo":{{"full_name":"o/r"}}}}"#);
        let found = task_pr_over(Paths(vec![
            ("/issues/41", pr_issue()),
            ("/pulls/41", pr_reply(&head)),
        ]))
        .await;
        assert_eq!(found, Ok(Some(("codex/q1-x".into(), sha))));
    }

    /// hgl-ai#1215: each failed step reaches the prep-failed note by name, with its error.
    #[tokio::test]
    async fn task_pr_errors_name_the_step_and_the_error() {
        let sha = "a".repeat(40);
        let err = async |issue: hgl_ai_gh::exec::Output, pull: hgl_ai_gh::exec::Output| {
            task_pr_over(Paths(vec![("/issues/41", issue), ("/pulls/41", pull)]))
                .await
                .unwrap_err()
        };
        let gone = err(refusal("gh: Not Found (HTTP 404)"), pr_reply("{}")).await;
        assert_eq!(gone, "issue lookup: no such issue");
        let down = err(refusal("gh: HTTP 500"), pr_reply("{}")).await;
        assert!(down.starts_with("issue lookup: "), "{down}");
        assert!(down.contains("could not read"), "{down}");
        let unreadable = err(pr_issue(), refusal("gh: HTTP 500")).await;
        assert!(unreadable.starts_with("PR lookup: "), "{unreadable}");
        let malformed = err(pr_issue(), pr_reply(r#"{"ref":"b","sha":"short"}"#)).await;
        assert!(malformed.starts_with("PR lookup: "), "{malformed}");
        assert!(malformed.contains("head.sha"), "{malformed}");
        let sourceless = err(
            pr_issue(),
            pr_reply(&format!(r#"{{"ref":"b","sha":"{sha}"}}"#)),
        )
        .await;
        assert!(sourceless.starts_with("PR source: "), "{sourceless}");
        let bad_branch = err(
            pr_issue(),
            pr_reply(&format!(
                r#"{{"ref":"-b","sha":"{sha}","repo":{{"full_name":"o/r"}}}}"#
            )),
        )
        .await;
        assert!(bad_branch.starts_with("PR source: "), "{bad_branch}");
    }

    /// A task PR from a verified other repository is absent; one whose source the forge does
    /// not report is an error, so the bridge never creates the task branch past it.
    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn task_pr_tells_a_foreign_source_from_an_unreadable_one() {
        let d = tempfile::tempdir().unwrap();
        let script = |head: &str| {
            format!(
                r#"case "$*" in
          */issues/*) echo '{{"number":41,"state":"open","pull_request":{{}}}}';;
          */pulls/*) echo '{{"number":41,"state":"open","merged":false,"merge_commit_sha":null,"mergeable":null,"draft":false,"mergeable_state":"unknown","base":{{"ref":"main"}},"head":{head}}}';;
          *) exit 1;; esac"#
            )
        };
        let sha = "a".repeat(40);
        let gh = fake_gh(
            d.path(),
            &script(&format!(
                r#"{{"ref":"b","sha":"{sha}","repo":{{"full_name":"fork/r"}}}}"#
            )),
        );
        assert_eq!(
            task_pr(&forge_of(&gh, "o", "r"), "o", "r", 41)
                .await
                .unwrap(),
            None
        );
        let gh = fake_gh(
            d.path(),
            &script(&format!(r#"{{"ref":"b","sha":"{sha}"}}"#)),
        );
        assert!(
            task_pr(&forge_of(&gh, "o", "r"), "o", "r", 41)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn open_branch_head_requires_exact_branch_and_source_repository() {
        let d = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            d.path(),
            r#"echo '[{"number":5,"merged_at":null,"head":{"ref":"codex/q231-new","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","repo":{"full_name":"foreign/r"}}}]'"#,
        );
        assert_eq!(
            branch_pr_head(
                &forge_of(&gh, "o", "r"),
                "o",
                "r",
                "codex/q231-new",
                BranchPulls::Open,
                None
            )
            .await
            .unwrap(),
            None
        );
        let gh = fake_gh(
            d.path(),
            r#"echo '[{"number":5,"merged_at":null,"head":{"ref":"codex/q231-new","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","repo":{"full_name":"o/r"}}}]'"#,
        );
        assert_eq!(
            branch_pr_head(
                &forge_of(&gh, "o", "r"),
                "o",
                "r",
                "codex/q231-new",
                BranchPulls::Open,
                None
            )
            .await
            .unwrap(),
            Some("a".repeat(40))
        );
        assert_eq!(
            branch_pr_head(
                &forge_of(&gh, "o", "r"),
                "o",
                "r",
                "codex/q231-other",
                BranchPulls::Open,
                None
            )
            .await
            .unwrap(),
            None
        );
    }

    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn the_title_from_the_rest_issue() {
        let d = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            d.path(),
            r#"echo '{"number":27,"state":"open","title":"[T; N] array literals"}'"#,
        );
        assert_eq!(
            issue_title(&forge_of(&gh, "o", "hgl-ai"), "hgl-ai", 27)
                .await
                .unwrap(),
            "[T; N] array literals"
        );
        let args = std::fs::read_to_string(d.path().join("args")).unwrap();
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            [
                "api",
                "--include",
                "--method",
                "GET",
                "--hostname",
                "github.com",
                "--",
                "repos/o/hgl-ai/issues/27"
            ]
        );
        let env = std::fs::read_to_string(d.path().join("env")).unwrap();
        assert_eq!(env.trim(), "prompt=1 token=t0k");
    }

    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn a_failed_gh_gives_a_bounded_reason_without_its_output() {
        let d = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            d.path(),
            "echo 'GraphQL: Could not resolve to an Issue with the number of 27.' >&2; exit 1",
        );
        let why = issue_title(&forge_of(&gh, "o", "hgl-ai"), "hgl-ai", 27)
            .await
            .unwrap_err();
        assert!(
            why.contains("could not read bounded GitHub response"),
            "{why}"
        );
        assert!(!why.contains("Could not resolve"), "{why}");
    }

    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn bad_json_and_a_missing_title_are_reasons() {
        let d = tempfile::tempdir().unwrap();
        let gh = fake_gh(d.path(), "echo 'not json'");
        let why = issue_title(&forge_of(&gh, "o", "r"), "r", 1)
            .await
            .unwrap_err();
        assert!(why.contains("repos/o/r/issues/1"), "{why}");
        let gh = fake_gh(d.path(), r#"echo '{"number":1,"state":"open","title":7}'"#);
        let why = issue_title(&forge_of(&gh, "o", "r"), "r", 1)
            .await
            .unwrap_err();
        assert!(why.contains("no title"), "{why}");
    }

    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn a_gh_that_hangs_times_out() {
        let d = tempfile::tempdir().unwrap();
        let mut gh = fake_gh(d.path(), "exec sleep 30");
        gh.timeout = Duration::from_millis(200);
        let start = std::time::Instant::now();
        let why = issue_title(&forge_of(&gh, "o", "r"), "r", 1)
            .await
            .unwrap_err();
        assert!(
            why.contains("could not read bounded GitHub response"),
            "{why}"
        );
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    /// The bridge calls it on a blocking thread of its runtime; an unreadable token file
    /// fails the lookup, not the bridge.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[cfg(feature = "integration-tests")]
    async fn the_blocking_lookup_and_a_bad_token_file() {
        let d = tempfile::tempdir().unwrap();
        let mut owner = Config::new("h");
        owner.github.owner = "o".into();
        let t = GhTitle {
            gh: Ok(fake_gh(
                d.path(),
                r#"echo '{"number":3,"state":"open","title":"Hello"}'"#,
            )),
            settings: Ok(Settings::from_config(&owner).unwrap()),
            rt: tokio::runtime::Handle::current(),
        };
        let got = tokio::task::spawn_blocking(move || t.issue_title("r", 3))
            .await
            .unwrap();
        assert_eq!(got.as_deref(), Ok("Hello"));

        let mut cfg = Config::new("h");
        cfg.github.token_file = Some(d.path().join("missing.token").display().to_string());
        let t = GhTitle::new(&cfg);
        let got = tokio::task::spawn_blocking(move || t.issue_title("r", 3))
            .await
            .unwrap();
        assert!(got.unwrap_err().contains("missing.token"));
    }

    /// hgl-ai#1262: a repository another forge serves is read through that forge's port
    /// with its own token. An unreadable GitHub token file, which fails every GitHub-served
    /// lookup, plays no part, and no `gh` is run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn forge_task_reads_survive_invalid_ready_routing_and_missing_github_credentials() {
        use hgl_ai_gh::forge::{ForgeProvider, ResolvedRepo, RoleCredential};
        use hgl_ai_roles::ReadyLookup as _;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let log = log.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&buf).into_owned();
                    log.lock()
                        .unwrap()
                        .push(head.split(' ').nth(1).unwrap_or_default().to_owned());
                    let body = if head.contains("/pulls?state=open") {
                        r#"[{"number":8,"head":{"ref":"codex/q7-ready","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","repo":{"full_name":"o/alpha"}}}]"#
                    } else if head.contains("/issues/8/comments") {
                        r#"[{"id":1,"user":{"login":"bot"},"created_at":"2026-12-13T01:00:00Z","body":"[codex] (w1) Ready: alpha#8 at aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}]"#
                    } else if head.contains("/pulls/main/codex%2Fq7-fix") {
                        r#"{"state":"closed","merged":false,"base":{"ref":"main","repo":{"full_name":"o/alpha"}},"head":{"ref":"codex/q7-fix","repo":{"full_name":"o/alpha"}}}"#
                    } else if head.contains("/pulls") {
                        "[]"
                    } else {
                        r#"{"number":7,"state":"open","title":"Forge title"}"#
                    };
                    let total = if body == "[]" {
                        "X-Total-Count: 0\r\n"
                    } else if body.starts_with('[') {
                        "X-Total-Count: 1\r\n"
                    } else {
                        ""
                    };
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{total}\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        let d = tempfile::tempdir().unwrap();
        let token = d.path().join("forge.token");
        std::fs::write(&token, "loopback-token\n").unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let mut cfg = Config::new("h");
        cfg.github.owner = "o".into();
        cfg.github.note_authors.push("bot".into());
        cfg.github.repos.push("alpha".into());
        cfg.github.review_pools.insert(
            "alpha".into(),
            hgl_ai_config::ReviewPool {
                seats: vec![Seat::new("r1").unwrap()],
                ..Default::default()
            },
        );
        cfg.github.coord_seat.clone_from(&cfg.github.controller);
        assert!(
            cfg.github
                .review_destination("alpha", &cfg.controller().unwrap())
                .is_err()
        );
        assert!(Settings::from_config(&cfg).is_err());
        // Use the bridge constructor with the bad typed route, substituting only
        // the loopback transport and credentials for the forge reads.
        let mut t = GhTitle::new(&cfg);
        t.gh = Err("token file unreadable".into());
        let settings = t.settings.as_mut().unwrap();
        settings.resolved_repos.insert(
            settings.repo_name("alpha"),
            ResolvedRepo::new(
                "alpha",
                ForgeProvider::Forgejo,
                "o",
                base.clone(),
                format!("{base}/api/v1"),
                format!("{base}/o/alpha.git"),
            ),
        );
        settings.repo_credentials.insert(
            settings.repo_name("alpha"),
            RoleCredential {
                role: Some("coordinator".into()),
                token_file: Some(token),
                landing_token_file: None,
            },
        );
        let t = Arc::new(t);
        let (forge_side, github_side) = (t.clone(), t);
        let got = tokio::task::spawn_blocking({
            let forge_side = forge_side.clone();
            move || forge_side.issue_title("alpha", 7)
        })
        .await
        .unwrap();
        assert_eq!(got.as_deref(), Ok("Forge title"));
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            ["/api/v1/repos/o/alpha/issues/7"]
        );
        // The rest of a task's startup lookups (hgl-ai#1738): each reaches the forge's port
        // and answers, where the unreadable GitHub credential would have failed it.
        let (rest, ready) = tokio::task::spawn_blocking(move || {
            use hgl_ai_roles::TaskPulls as _;
            (
                (
                    forge_side.lookup("alpha", async |forge, owner| {
                        merged_branch(forge, owner, "alpha", "main", "codex/q7-fix").await
                    }),
                    forge_side.open_branch_head("alpha", "codex/q7-fix"),
                    forge_side.task_pr("alpha", 7),
                ),
                forge_side.posted_ready("alpha", "codex/q7-ready", &"a".repeat(40), "w1"),
            )
        })
        .await
        .unwrap();
        assert_eq!(rest, (Ok(false), Ok(None), Ok(None)));
        assert_eq!(
            ready.unwrap(),
            Some(PostedReady {
                pr: 8,
                head: "a".repeat(40)
            })
        );
        assert!(seen.lock().unwrap().len() > 1, "{:?}", seen.lock().unwrap());
        // A GitHub-served repository still reports its credential failure.
        let got = tokio::task::spawn_blocking(move || github_side.issue_title("beta", 7))
            .await
            .unwrap();
        assert_eq!(got.unwrap_err(), "token file unreadable");
    }

    impl HupSource for tokio::sync::mpsc::UnboundedReceiver<()> {
        async fn recv(&mut self) {
            let _ = tokio::sync::mpsc::UnboundedReceiver::recv(self).await;
        }
    }

    fn seat_named(name: &str) -> hgl_ai_config::SeatConfig {
        hgl_ai_config::SeatConfig {
            name: Seat::new(name).unwrap(),
            role: hgl_ai_proto::Role::Implementor,
            binding: hgl_ai_config::Binding {
                profile: None,
                runtime: hgl_ai_proto::Runtime::Codex,
                family: Some(hgl_ai_proto::Family::Gpt),
                tier: None,
                model: Some("gpt-test".into()),
                effort: None,
            },
            cost: None,
            qualities: vec![],
            fallback: vec![],
            memcap_gb: None,
            headless: false,
        }
    }

    fn fixture_has_work(path: &std::path::Path) -> std::result::Result<bool, String> {
        let dir = path.parent().unwrap();
        config_has_work(path, &[], |cfg| {
            let files =
                hgl_ai_bus::privilege::Inventory::scan(cfg, dir, None, |p| Ok(dir.join(p)))?;
            files.check_bridge(cfg, &dir.join(&cfg.hub.token_file))
        })
    }

    async fn settle_paused(task: &tokio::task::JoinHandle<IdleOutcome>, ticks: usize) {
        for _ in 0..ticks {
            tokio::time::advance(Duration::from_millis(600)).await;
            tokio::task::yield_now().await;
            if task.is_finished() {
                break;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idle_daemon_reloads_when_config_adds_a_seat() {
        let d = tempfile::tempdir().unwrap();
        let cfg_path = d.path().join("config.toml");
        let mut cfg = Config::new("h");
        cfg.save(&cfg_path).unwrap();
        let initial_id = hgl_ai_bus::upgrade::BinaryId::of(&cfg_path).ok();

        let (hup_tx, mut hup_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (_rep_tx, mut rep_rx) = watch::channel(false);
        let (_term_tx, term_rx) = tokio::sync::oneshot::channel::<()>();
        let path_for_task = cfg_path.clone();
        let task = tokio::spawn(async move {
            let mut successor = None;
            wait_for_seats(
                &path_for_task,
                initial_id,
                Duration::from_millis(500),
                || true,
                fixture_has_work,
                &mut hup_rx,
                &mut rep_rx,
                async move {
                    let _ = term_rx.await;
                },
                &mut successor,
            )
            .await
        });

        settle_paused(&task, 3).await;
        assert!(!task.is_finished(), "stays idle when no seats exist");

        // Changing an unrelated field or saving invalid TOML keeps the daemon idle.
        cfg.host = "h2".into();
        cfg.save(&cfg_path).unwrap();
        settle_paused(&task, 3).await;
        assert!(!task.is_finished());

        std::fs::write(&cfg_path, "not valid toml [[[").unwrap();
        settle_paused(&task, 3).await;
        assert!(!task.is_finished());

        // Adding a seat triggers a reload on the next config poll.
        cfg.seats.push(seat_named("w1"));
        cfg.save(&cfg_path).unwrap();
        settle_paused(&task, 5).await;
        assert_eq!(task.await.unwrap(), IdleOutcome::Reload);
        drop(hup_tx);
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_reload_takes_only_the_sighup_that_asked_for_it() {
        let d = tempfile::tempdir().unwrap();
        let cfg_path = d.path().join("config.toml");
        let mut cfg = Config::new("h");
        cfg.save(&cfg_path).unwrap();
        let before = hgl_ai_bus::upgrade::BinaryId::of(&cfg_path).ok();
        cfg.seats.push(seat_named("w1"));
        cfg.save(&cfg_path).unwrap();
        let after = hgl_ai_bus::upgrade::BinaryId::of(&cfg_path).ok();

        // (config seen as changed, SIGHUP reloads, SIGHUPs queued, SIGHUPs left)
        for (changed, reloads, queued, left) in [
            // The config poll wins over the SIGHUP that asked for the reload.
            (true, true, 1, 0),
            // The SIGHUP triggers the reload: the next one is a handover.
            (false, true, 2, 1),
            // An A/B slot drains on it.
            (true, false, 1, 1),
        ] {
            let (hup_tx, mut hup_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
            let (_rep_tx, mut rep_rx) = watch::channel(false);
            for _ in 0..queued {
                hup_tx.send(()).unwrap();
            }
            let outcome = wait_for_seats(
                &cfg_path,
                if changed { before } else { after },
                Duration::from_secs(3600),
                || reloads,
                fixture_has_work,
                &mut hup_rx,
                &mut rep_rx,
                std::future::pending(),
                &mut None,
            )
            .await;
            assert_eq!(outcome, IdleOutcome::Reload);
            assert_eq!(hup_rx.len(), left, "changed={changed} reloads={reloads}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idle_daemon_handles_sighup_as_reload_or_handover() {
        let d = tempfile::tempdir().unwrap();
        let cfg_path = d.path().join("config.toml");
        let mut cfg = Config::new("h");
        cfg.save(&cfg_path).unwrap();
        let initial_id = hgl_ai_bus::upgrade::BinaryId::of(&cfg_path).ok();

        // Outside systemd A/B handover (`hup_reloads = true`): SIGHUP checks config and
        // stays idle until seats exist, then reloads immediately.
        let (hup_tx, mut hup_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (_rep_tx, mut rep_rx) = watch::channel(false);
        let (_term_tx, term_rx) = tokio::sync::oneshot::channel::<()>();
        let path_for_task = cfg_path.clone();
        let task = tokio::spawn(async move {
            let mut successor = None;
            wait_for_seats(
                &path_for_task,
                initial_id,
                Duration::from_secs(3600),
                || true,
                fixture_has_work,
                &mut hup_rx,
                &mut rep_rx,
                async move {
                    let _ = term_rx.await;
                },
                &mut successor,
            )
            .await
        });
        tokio::task::yield_now().await;
        hup_tx.send(()).unwrap();
        tokio::task::yield_now().await;
        assert!(!task.is_finished());

        cfg.seats.push(seat_named("w1"));
        cfg.save(&cfg_path).unwrap();
        hup_tx.send(()).unwrap();
        assert_eq!(task.await.unwrap(), IdleOutcome::Reload);

        // Under systemd A/B handover (`hup_reloads = false`): SIGHUP exits 0 cleanly.
        let (hup_tx, mut hup_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (_rep_tx, mut rep_rx) = watch::channel(false);
        let (_term_tx, term_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let mut successor = None;
            wait_for_seats(
                &cfg_path,
                hgl_ai_bus::upgrade::BinaryId::of(&cfg_path).ok(),
                Duration::from_secs(3600),
                || false,
                fixture_has_work,
                &mut hup_rx,
                &mut rep_rx,
                async move {
                    let _ = term_rx.await;
                },
                &mut successor,
            )
            .await
        });
        tokio::task::yield_now().await;
        hup_tx.send(()).unwrap();
        assert_eq!(task.await.unwrap(), IdleOutcome::Exit(EXIT_OK));
    }

    #[tokio::test(start_paused = true)]
    async fn idle_daemon_handles_replaced_binary_and_shutdown() {
        let d = tempfile::tempdir().unwrap();
        let cfg_path = d.path().join("config.toml");
        Config::new("h").save(&cfg_path).unwrap();

        for (successor, send_hup, want) in [
            (None, false, hgl_ai_bus::upgrade::EXIT_RESTART),
            (
                Some(Err("unit busy")),
                false,
                hgl_ai_bus::upgrade::EXIT_RESTART,
            ),
            (Some(Ok(())), true, EXIT_OK),
        ] {
            let path = cfg_path.clone();
            let id = hgl_ai_bus::upgrade::BinaryId::of(&path).ok();
            let (hup_tx, mut hup_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
            let (rep_tx, mut rep_rx) = watch::channel(false);
            let (_term_tx, term_rx) = tokio::sync::oneshot::channel::<()>();
            let start = successor.map(|r: Result<(), &str>| -> Successor {
                Box::new(move || r.map_err(anyhow::Error::msg))
            });
            let task = tokio::spawn(async move {
                let mut successor = start;
                wait_for_seats(
                    &path,
                    id,
                    Duration::from_secs(3600),
                    || false,
                    fixture_has_work,
                    &mut hup_rx,
                    &mut rep_rx,
                    async move {
                        let _ = term_rx.await;
                    },
                    &mut successor,
                )
                .await
            });
            tokio::task::yield_now().await;
            rep_tx.send_replace(true);
            if send_hup {
                tokio::task::yield_now().await;
                hup_tx.send(()).unwrap();
            }
            assert_eq!(task.await.unwrap(), IdleOutcome::Exit(want));
        }

        let id = hgl_ai_bus::upgrade::BinaryId::of(&cfg_path).ok();
        let (_hup_tx, mut hup_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (_rep_tx, mut rep_rx) = watch::channel(false);
        let (term_tx, term_rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let mut successor = None;
            wait_for_seats(
                &cfg_path,
                id,
                Duration::from_secs(3600),
                || true,
                fixture_has_work,
                &mut hup_rx,
                &mut rep_rx,
                async move {
                    let _ = term_rx.await;
                },
                &mut successor,
            )
            .await
        });
        tokio::task::yield_now().await;
        term_tx.send(()).unwrap();
        assert_eq!(task.await.unwrap(), IdleOutcome::Exit(EXIT_OK));
    }
}
