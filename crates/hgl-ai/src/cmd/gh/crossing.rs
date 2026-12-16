//! Agent callers delegate the complete gated operation. The helper acquires its own
//! landing lock and uses only the landing user's installed configuration and binaries.
use super::*;
use anyhow::Context as _;
use hgl_ai_config::forge_install::ForgeRole;
use hgl_ai_install::LANDING_HELPER as HELPER;
use hgl_ai_proto::build::PrRecipe;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::time::Instant;

use land::service::MAX_HELPER_TIME;
const TERM_GRACE: Duration = Duration::from_secs(10);

struct Signals {
    term: Signal,
    interrupt: Signal,
    hangup: Signal,
}

impl Signals {
    fn install() -> std::io::Result<Self> {
        Ok(Self {
            term: signal(SignalKind::terminate())?,
            interrupt: signal(SignalKind::interrupt())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    async fn stop(&mut self, deadline: Instant) -> NotReady {
        tokio::select! {
            _ = self.term.recv() => NotReady("landing interrupted by SIGTERM".into()),
            _ = self.interrupt.recv() => NotReady("landing interrupted by SIGINT".into()),
            _ = self.hangup.recv() => NotReady("landing interrupted by SIGHUP".into()),
            _ = tokio::time::sleep_until(deadline) => NotReady("landing helper deadline reached".into()),
        }
    }
}

const REQUEST_LIMIT: usize = 64 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) enum Operation {
    Land(LandArgs),
    Once(GateArgs),
    TrainFront(hgl_ai_gh::train::Front),
}

impl Operation {
    fn budget(&self) -> Duration {
        match self {
            Self::Land(a) if !a.timeout.is_zero() => a.timeout.min(MAX_HELPER_TIME),
            _ => MAX_HELPER_TIME,
        }
    }

    fn target(&self) -> (&str, u64, &str) {
        let g = match self {
            Self::Land(a) => &a.gate,
            Self::Once(g) => g,
            Self::TrainFront(f) => return (&f.repo, f.pr, &f.head),
        };
        (&g.repo, g.pr, &g.head)
    }

    fn options(&self) -> Option<(&GateArgs, LandOpts)> {
        let a = match self {
            Self::Land(a) => a,
            Self::Once(g) => return Some((g, g.opts())),
            Self::TrainFront(_) => return None,
        };
        let mut o = a.gate.opts();
        o.timeout = a.timeout;
        o.interval = a.interval;
        o.sync_pins = !a.no_pins;
        o.trailer = a.trailer.clone();
        o.footer = a.footer.clone();
        o.lock_wait = a.gate.lock_wait.unwrap_or(LandOpts::default().lock_wait);
        Some((&a.gate, o))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    operation: Operation,
    json: bool,
}

pub(super) async fn run(
    ctx: &Ctx,
    cfg: &hgl_ai_config::Config,
    s: &Settings,
    gh: &GhCli,
    op: Operation,
) -> anyhow::Result<i32> {
    if let Some((gate, opts)) = op.options()
        && gate.dry_run
    {
        let bus = dry_run_bus(cfg, "verdicts and receipts are").await;
        let result = land::plan(
            &ReadOnly(gh.clone()),
            s,
            bus.as_ref(),
            &gate.repo,
            gate.pr,
            &gate.head,
            &opts,
        )
        .await
        .map_err(lift)?;
        return report(ctx, result);
    }
    let bus = Bus::connect(cfg).await?;
    if cfg.github.landing_via_sudo {
        let (repo, pr, head) = op.target();
        check_target(repo, pr, head)?;
        if bus
            .state_get(hgl_ai_gh::state::KEY_HOLD)
            .await?
            .is_some_and(|h| hgl_ai_gh::table::hold_active(&h.value, chrono::Utc::now()))
        {
            return Err(NotReady("landing deferred while GitHub is on hold".into()).into());
        }
        let main = match &op {
            Operation::TrainFront(f) => f.main.clone(),
            _ => hgl_ai_gh::merge::current_main_for(gh, s, repo)
                .await
                .map_err(lift)?,
        };
        let mut cmd = sudo_helper(&hgl_ai_config::install::InstallProfile::load()?.lander_user);
        cmd.args([repo, &pr.to_string(), head, &main]);
        let train = matches!(op, Operation::TrainFront(_));
        if train {
            // Forward helper diagnostics from the train's process into its own journal.
            cmd.stderr(Stdio::piped());
        }
        let budget = op.budget();
        let data = serde_json::to_vec(&Request {
            operation: op,
            json: ctx.json,
        })?;
        anyhow::ensure!(
            data.len() <= REQUEST_LIMIT,
            "landing options exceed size limit"
        );
        let code = supervise_client(cmd, &data, budget + TERM_GRACE * 2).await?;
        if train {
            eprintln!("#{pr}: train landing helper exit {code}");
        }
        return Ok(code);
    }
    Box::pin(execute(ctx, cfg, s, gh, &bus, op, None)).await
}

/// The landing helper staging pull request `request.pr`'s review recipe as the lander
/// (hgl-ai#1550). The helper reads the recipe from the forge itself; the caller names only
/// the recipe target, pull request, head, seat and optional source repository.
pub(crate) fn review_recipe_helper(
    lander: &str,
    request: &PrRecipe,
    seat: &hgl_ai_proto::Seat,
) -> tokio::process::Command {
    let mut cmd = sudo_helper(lander);
    cmd.stdin(Stdio::null()).args([
        "--review-recipe",
        &request.repo,
        &request.pr.to_string(),
        &request.head,
        seat.as_str(),
    ]);
    if let Some(source_repo) = &request.source_repo {
        cmd.arg(source_repo);
    }
    cmd
}

/// The controller's bridge runs outside the turn's user namespace. Only the
/// host's checked profile can select the account for this fixed helper.
pub(crate) async fn stage_review(seat: Seat, request: PrRecipe) -> Result<u64, String> {
    use hgl_ai_bridge::note_send::{indeterminate_review, refusal};

    check_target(&request.repo, request.pr, &request.head).map_err(|e| e.to_string())?;
    if let Some(source) = &request.source_repo {
        check_repo(source).map_err(|e| e.to_string())?;
    }
    let profile = hgl_ai_config::install::InstallProfile::load().map_err(|e| e.to_string())?;
    let helper = review_recipe_helper(&profile.lander_user, &request, &seat)
        .env_clear()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("running the review recipe helper: {e}"))?;
    // Once started, the helper can lose the hub acknowledgement or exit
    // after publishing but before writing a complete receipt.
    let output = helper
        .wait_with_output()
        .await
        .map_err(indeterminate_review)?;
    if !output.status.success() {
        return Err(indeterminate_review(format!(
            "review recipe helper {}: {}",
            output.status,
            refusal(String::from_utf8_lossy(&output.stderr))
        )));
    }
    review_revision(&request, &output.stdout)
        .ok_or_else(|| indeterminate_review("unexpected review recipe helper response"))
}

// The installed helper prints the same receipt as a direct PR import.
fn review_revision(request: &PrRecipe, stdout: &[u8]) -> Option<u64> {
    let PrRecipe { repo, pr, head, .. } = request;
    std::str::from_utf8(stdout)
        .ok()?
        .trim()
        .strip_prefix(&format!("review-recipe.{repo} revision "))?
        .strip_suffix(&format!(" (#{pr} at {head})"))?
        .parse()
        .ok()
        .filter(|revision| *revision > 0)
}

fn sudo_helper(lander: &str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("/usr/bin/sudo");
    cmd.args(["-n", "-u", lander, "--", HELPER])
        .stdin(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

async fn supervise_client(
    mut cmd: tokio::process::Command,
    data: &[u8],
    budget: Duration,
) -> anyhow::Result<i32> {
    let mut signals = Signals::install()?;
    let mut child = cmd.spawn()?;
    let pid = child.id().expect("just spawned") as libc::pid_t;
    let stderr = child.stderr.take();
    let forward_stderr = async {
        if let Some(mut pipe) = stderr {
            tokio::io::copy(&mut pipe, &mut tokio::io::stderr()).await?;
        }
        Ok::<_, std::io::Error>(())
    };
    let request = async {
        let mut pipe = child.stdin.take().expect("piped");
        let sent = pipe.write_all(data).await;
        drop(pipe);
        let status = child.wait().await?;
        // sudo or the launcher can refuse before reading stdin. Keep that
        // refusal's stderr and exit code even if our write saw a broken pipe.
        if status.success() {
            sent?;
        }
        Ok::<_, std::io::Error>(status)
    };
    let result = tokio::select! {
        biased;
        why = signals.stop(Instant::now() + budget) => Err(why.into()),
        r = async { tokio::try_join!(request, forward_stderr) } =>
            r.map(|(status, ())| status.code().unwrap_or(1)).map_err(Into::into),
    };
    if result.is_err() && child.try_wait()?.is_none() {
        // The unreaped child owns this PID. sudo forwards TERM to the helper.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        match tokio::time::timeout(TERM_GRACE, child.wait()).await {
            Ok(status) => {
                status?;
            }
            Err(_) => child.kill().await?,
        }
    }
    result
}

pub(super) fn landing_host_id(cfg: &hgl_ai_config::Config) -> anyhow::Result<String> {
    let id = hgl_ai_bus::holder::host_id(&cfg.data_dir()?);
    // Two containers can share a data directory while seeing different live PIDs.
    #[cfg(target_os = "linux")]
    let id = {
        use std::os::unix::fs::MetadataExt;
        format!("{id}-{}", std::fs::metadata("/proc/self/ns/pid")?.ino())
    };
    Ok(id)
}

pub(super) async fn release_stale(
    ctx: &Ctx,
    cfg: &hgl_ai_config::Config,
    repo: &str,
    dry_run: bool,
) -> anyhow::Result<i32> {
    hgl_ai_proto::build::check_repo(repo).map_err(|_| anyhow::anyhow!("invalid repository"))?;
    if cfg.github.landing_via_sudo {
        let bus = Bus::connect(cfg).await?;
        let key = hgl_ai_proto::land_lock_key(&hgl_ai_proto::repo_key(repo));
        if let Some(lease) = bus.lock_snapshot(&key).await? {
            let id = landing_host_id(cfg)?;
            if !local_installation(lease.holder(), &cfg.host, &id) {
                let profile = hgl_ai_config::install::InstallProfile::load()?;
                let cmd = stale_helper_command(repo, dry_run, ctx.json, &profile.lander_user)?;
                return supervise_client(cmd, &[], Duration::from_secs(30)).await;
            }
        }
    }
    release_local(ctx, cfg, repo, dry_run).await
}

fn stale_helper_command(
    repo: &str,
    dry_run: bool,
    json: bool,
    lander: &str,
) -> anyhow::Result<tokio::process::Command> {
    check_repo(repo)?;
    // The same dedicated installation that recorded the holder checks its PID.
    let mut cmd = sudo_helper(lander);
    cmd.args([
        "--release-stale",
        repo,
        if dry_run { "check" } else { "release" },
        if json { "json" } else { "text" },
    ]);
    Ok(cmd)
}

pub(super) async fn release_delegated(
    ctx: &Ctx,
    cfg: &hgl_ai_config::Config,
    repo: &str,
    dry_run: bool,
) -> anyhow::Result<i32> {
    authorize_repo(cfg, repo)?;
    release_local(ctx, cfg, repo, dry_run).await
}

async fn release_local(
    ctx: &Ctx,
    cfg: &hgl_ai_config::Config,
    repo: &str,
    dry_run: bool,
) -> anyhow::Result<i32> {
    let key = hgl_ai_proto::land_lock_key(&hgl_ai_proto::repo_key(repo));
    let bus = Bus::connect(cfg).await?;
    let status = if let Some(lease) = bus.lock_snapshot(&key).await? {
        let id = landing_host_id(cfg)?;
        if !dead_local_landing(lease.holder(), &cfg.host, &id) {
            return Err(NotReady(
                "cannot prove the landing holder is gone on this installation".into(),
            )
            .into());
        }
        if dry_run {
            "would release"
        } else if lease.release_unchanged().await? {
            "released"
        } else {
            return Err(NotReady("landing lease changed during recovery".into()).into());
        }
    } else {
        "already free"
    };
    if ctx.json {
        println!("{}", serde_json::json!({"lock":key, "status":status}));
    } else {
        println!("{key}: {status}");
    }
    Ok(EXIT_OK)
}

fn local_installation(holder: &str, host: &str, id: &str) -> bool {
    holder.starts_with(&format!("{host} pid ")) && holder.ends_with(&format!(") id {id}"))
}

fn dead_local_landing(holder: &str, host: &str, id: &str) -> bool {
    let Some((pid, _)) = holder
        .strip_prefix(&format!("{host} pid "))
        .and_then(|s| s.strip_suffix(&format!(") id {id}")))
        .and_then(|s| s.split_once(" ("))
    else {
        return false;
    };
    let Ok(pid) = pid.parse::<libc::pid_t>() else {
        return false;
    };
    // Signal zero only tests existence. EPERM and every uncertain result leave the lease.
    pid > 0
        && unsafe { libc::kill(pid, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

fn check_repo(repo: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        hgl_ai_proto::build::check_repo(repo).is_ok()
            && !repo.starts_with('-')
            && !repo.bytes().any(|b| b.is_ascii_uppercase()),
        "invalid landing helper target"
    );
    Ok(())
}

fn authorize_repo(cfg: &hgl_ai_config::Config, repo: &str) -> anyhow::Result<()> {
    check_repo(repo)?;
    anyhow::ensure!(
        cfg.github.repos.iter().any(|allowed| allowed == repo),
        "invalid landing helper target"
    );
    Ok(())
}

fn check_target(repo: &str, pr: u64, head: &str) -> anyhow::Result<()> {
    check_repo(repo)?;
    anyhow::ensure!(
        pr > 0 && hgl_ai_proto::check_head(head).is_ok(),
        "invalid landing helper target"
    );
    Ok(())
}

fn decode(
    input: impl Read,
    repo: &str,
    pr: u64,
    head: &str,
    main: &str,
) -> anyhow::Result<Request> {
    check_target(repo, pr, head)?;
    anyhow::ensure!(
        hgl_ai_proto::check_head(main).is_ok(),
        "invalid landing helper main"
    );
    let mut bytes = Vec::new();
    input
        .take(REQUEST_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() <= REQUEST_LIMIT,
        "landing options exceed size limit"
    );
    let request: Request =
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid landing options"))?;

    anyhow::ensure!(
        request.operation.target() == (repo, pr, head),
        "landing target mismatch"
    );
    if let Operation::TrainFront(f) = &request.operation {
        anyhow::ensure!(f.main == main, "train landing main mismatch");
    }
    if let Some((g, _)) = request.operation.options() {
        anyhow::ensure!(
            !g.dry_run && !g.triaged && !g.hygiene_read && g.closes.is_none(),
            "delegated landings require the configured gate and registered task"
        );
    }
    Ok(request)
}

/// Bind the installed lander's credential only to the
/// authorized target. Neither the profile's read token nor a GitHub merge token
/// grants a Forgejo landing.
fn bind_landing_credentials(
    cfg: &hgl_ai_config::Config,
    s: &mut Settings,
    repo: &str,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !cfg.github.landing_via_sudo,
        "landing helper needs its dedicated configuration (see docs/install-profiles.md#auto-land-owner-setup)"
    );
    if s.github_serves(repo) {
        let credential = s.role_credential_for(repo);
        anyhow::ensure!(
            credential.landing_token_file.is_some(),
            "merge needs the merge token (see docs/install-profiles.md#auto-land-owner-setup)"
        );
        anyhow::ensure!(
            credential.token_file.is_some(),
            "landing helper needs its dedicated configuration and bot credential (see docs/install-profiles.md#auto-land-owner-setup)"
        );
    } else {
        // The resolved inventory is bounded by forge_install.profile and its owner.
        let lander = cfg
            .resolve_forge_install()?
            .filter(|install| install.repos.iter().any(|r| r == repo))
            .and_then(|install| install.credential)
            .filter(|c| c.role == ForgeRole::Lander)
            .context(
                "landing helper needs the installed Forgejo lander credential for this repository \
                 (see docs/install-profiles.md#auto-land-owner-setup)",
            )?;
        let credential = s
            .repo_credentials
            .get_mut(repo)
            .filter(|c| c.token_file.is_some())
            .context("landing helper needs the selected forge profile credential")?;
        credential.landing_token_file = Some(lander.file.into());
    }
    Ok(())
}

/// Pin sync can start or resume a second gated landing in this process. Check
/// its own target against the installed inventory before either landing starts.
fn bind_operation_credentials(
    cfg: &hgl_ai_config::Config,
    s: &mut Settings,
    operation: &Operation,
) -> anyhow::Result<()> {
    let (repo, _, _) = operation.target();
    let sync_pins = match operation {
        Operation::Land(a) => !a.no_pins,
        Operation::TrainFront(_) => true,
        Operation::Once(_) => false,
    };
    bind_targets(cfg, s, repo, sync_pins)
}

fn bind_targets(
    cfg: &hgl_ai_config::Config,
    s: &mut Settings,
    repo: &str,
    sync_pins: bool,
) -> anyhow::Result<()> {
    bind_landing_credentials(cfg, s, repo)?;
    if sync_pins && s.pin_sources().contains(&repo) {
        let wrapper = s.wrapper.clone();
        authorize_repo(cfg, &wrapper)?;
        bind_landing_credentials(cfg, s, &wrapper)?;
    }
    Ok(())
}

fn service_settings(cfg: &hgl_ai_config::Config) -> anyhow::Result<(Settings, Vec<String>)> {
    let mut s = Settings::from_config(cfg)?;
    let repos: Vec<_> = s.lander_repos()?.into_iter().map(str::to_owned).collect();
    anyhow::ensure!(
        !repos.is_empty(),
        "land serve needs an enabled repository in github.repos"
    );
    for repo in &repos {
        authorize_repo(cfg, repo)?;
        land::service::check_provider(&s, repo).map_err(lift)?;
        // Pin wrappers must have their own opt-in and pass this same loop.
        bind_landing_credentials(cfg, &mut s, repo)?;
    }
    Ok((s, repos))
}

pub(crate) async fn serve_landings(ctx: &Ctx) -> anyhow::Result<i32> {
    use hgl_ai_bus::upgrade;
    let cfg = ctx.load_config()?;
    let (mut s, repos) = service_settings(&cfg)?;
    s.landing_host_id = Some(landing_host_id(&cfg)?);
    let mut signals = Signals::install()?;
    let mut replaced = upgrade::watch_binary();
    let mut clients = std::collections::BTreeMap::new();
    for repo in repos {
        let target = hgl_ai_install::doctor::lander::service_target(&cfg, &s, &repo).await;
        anyhow::ensure!(
            target.level == hgl_ai_install::doctor::Level::Ok,
            "{}",
            target.line()
        );
        let gh = repo_gh_checked(&cfg, &s, &repo, GhLaunch::Unattended).await?;
        clients.insert(repo, gh.for_landing(&s));
    }
    let bus = Arc::new(Bus::connect(&cfg).await?);
    let mut service = land::service::Service::new(&s, &bus, clients).map_err(lift)?;
    let (result, release) = lock::drain_on_exit(bus.clone(), TERM_GRACE / 2, async {
        tokio::select! {
            _ = signals.term.recv() => Ok(EXIT_OK),
            _ = signals.interrupt.recv() => Ok(EXIT_OK),
            _ = signals.hangup.recv() => Ok(EXIT_OK),
            result = upgrade::until_stopped(upgrade::work(), Box::pin(service.run()),
                upgrade::fired(&mut replaced)) => match result {
                    Some(res) => res.map(|()| EXIT_OK).map_err(lift),
                    None => Ok(upgrade::EXIT_RESTART),
                }
        }
    })
    .await;
    helper_result(result, release)
}

pub(super) async fn receive(
    cfg: &hgl_ai_config::Config,
    s: &mut Settings,
    repo: &str,
    pr: u64,
    head: &str,
    main: &str,
) -> anyhow::Result<i32> {
    // The installed launcher fixes the config path. Authorize before reading stdin,
    // opening credentials or contacting the forge or the hub.
    authorize_repo(cfg, repo)?;
    let start = Instant::now();
    let mut signals = Signals::install()?;
    // A caller can keep stdin open. A plain reader thread lets the helper exit even
    // then (the Tokio runtime would wait for a blocking stdin task on shutdown).
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (repo_name, head_sha, main_sha) = (repo.to_owned(), head.to_owned(), main.to_owned());
    std::thread::spawn(move || {
        let _ = tx.send(decode(
            std::io::stdin().lock(),
            &repo_name,
            pr,
            &head_sha,
            &main_sha,
        ));
    });
    let request = tokio::select! {
        why = signals.stop(start + MAX_HELPER_TIME) => return Err(why.into()),
        r = rx => r??,
    };
    bind_operation_credentials(cfg, s, &request.operation)?;
    let ctx = Ctx {
        config_path: None,
        json: request.json,
    };
    let budget = request.operation.budget();
    let deadline = start + budget;
    // The gate divides its budget between polling and reconciliation. Give it
    // time to return the outcome before the process deadline cancels execution.
    let reconcile_until = start + budget.saturating_sub(Duration::from_secs(1));
    let stop = signals.stop(deadline);
    tokio::pin!(stop);
    let (gh, bus) = tokio::select! {
        why = &mut stop => return Err(why.into()),
        r = async {
            // The train validates its handoff under the lease before its first forge call.
            let gh = if matches!(request.operation, Operation::TrainFront(_)) {
                repo_gh(cfg, s, repo, GhLaunch::Unattended)?
            } else {
                repo_gh_checked(cfg, s, repo, GhLaunch::Unattended).await?
            };
            Ok::<_, anyhow::Error>((gh.for_landing(s), Arc::new(Bus::connect(cfg).await?)))
        } => r?,
    };
    eprintln!("landing helper checking the landing lock for {repo} #{pr}");
    let (result, release) = lock::drain_on_exit(bus.clone(), TERM_GRACE / 2, async {
        let work = Box::pin(execute(
            &ctx,
            cfg,
            s,
            &gh,
            &bus,
            request.operation,
            Some((main.as_bytes().try_into()?, reconcile_until)),
        ));
        match hgl_ai_gh::gate::interruptible(work, &mut stop).await {
            Ok(result) => result,
            Err((why, None)) => Err(why.into()),
            Err((why, Some(merged))) => {
                let mut outcome = merged.interrupted(&why.0).map_err(lift)?;
                outcome.line = land::status_line(&outcome.line);
                report(
                    &ctx,
                    Landing {
                        outcome,
                        after: Vec::new(),
                    },
                )
            }
        }
    })
    .await;
    helper_result(result, release)
}

fn helper_result(result: anyhow::Result<i32>, release: lock::LeaseRelease) -> anyhow::Result<i32> {
    use lock::LeaseRelease;
    match release {
        LeaseRelease::Released => result,
        LeaseRelease::Superseded => {
            eprintln!("warning: landing lease expired or was superseded before release");
            result
        }
        LeaseRelease::Unconfirmed => {
            // execute already reported completed work. Keep an existing failure
            // (including PARTIAL or an interrupt) and its exit classification.
            let cleanup = "lease release unconfirmed, check the lease before retrying";
            match result {
                Ok(code) => {
                    Err(NotReady(format!("landing returned exit {code}, {cleanup}")).into())
                }
                Err(error) => {
                    // The helper prints only Display. Put both facts in that
                    // message and retain the typed cause for exit_code_for.
                    let message = format!("{cleanup}. {error}");
                    Err(error.context(message))
                }
            }
        }
    }
}

async fn execute(
    ctx: &Ctx,
    cfg: &hgl_ai_config::Config,
    s: &Settings,
    gh: &GhCli,
    bus: &Bus,
    op: Operation,
    delegated: Option<([u8; 40], Instant)>,
) -> anyhow::Result<i32> {
    let builds = gate_builds(cfg)?;
    if let Operation::TrainFront(f) = &op {
        let kind = Box::pin(hgl_ai_gh::train::land_front(
            gh,
            s,
            bus,
            f,
            builds,
            delegated.map(|(_, deadline)| deadline),
        ))
        .await
        .map_err(front_error)?;
        println!("#{}: front landing {}", f.pr, kind.word());
        return Ok(if kind.satisfied() {
            EXIT_OK
        } else {
            crate::cmd::EXIT_NOT_READY
        });
    }
    let (g, mut o) = op.options().expect("ordinary landing options");
    o.builds = Some(builds);
    if let Some((main, deadline)) = delegated {
        o.gate.pinned_main = Some(main);
        o.gate.merge_until = Some(deadline);
        o.interval = o.interval.min(MAX_HELPER_TIME);
        o.lock_wait = g.lock_wait.unwrap_or(Duration::ZERO).min(MAX_HELPER_TIME);
    }
    let result = match &op {
        Operation::Land(_) => Box::pin(land::land(gh, s, bus, &g.repo, g.pr, &g.head, &o)).await,
        Operation::Once(_) => {
            Box::pin(land::merge_once(gh, s, bus, &g.repo, g.pr, &g.head, &o)).await
        }
        Operation::TrainFront(_) => unreachable!("handled above"),
    };
    let mut landing = result.map_err(lift)?;
    if delegated.is_some() {
        landing.outcome.line = land::status_line(&landing.outcome.line);
        for line in &mut landing.after {
            *line = land::status_line(line);
        }
    }
    report(ctx, landing)
}

// The gate and configuration can explain a refusal. Raw GitHub commands and
// response bodies may contain PR text and are unsuitable for the train journal.
fn front_error(error: hgl_ai_gh::Error) -> anyhow::Error {
    use hgl_ai_gh::Error;
    match error {
        Error::Command { .. } => anyhow::anyhow!("train landing GitHub command failed"),
        Error::Response { .. } => {
            anyhow::anyhow!("train landing received an invalid GitHub response")
        }
        Error::Bus(b) => b.into(),
        Error::Locked(_) | Error::LeaseLost(_) | Error::Held { .. } | Error::LandingStopped(_) => {
            NotReady(land::status_line(&error.to_string())).into()
        }
        other => anyhow::anyhow!(land::status_line(&other.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use serde_json::{Value, json};

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const MAIN: &str = "2222222222222222222222222222222222222222";

    #[derive(Parser)]
    struct Args {
        #[command(flatten)]
        land: LandArgs,
    }

    fn request(repo: &str, once: bool) -> Value {
        let land = Args::parse_from(["test", repo, "7", HEAD]).land;
        let operation = if once {
            Operation::Once(land.gate)
        } else {
            Operation::Land(land)
        };
        serde_json::to_value(Request {
            operation,
            json: true,
        })
        .unwrap()
    }

    #[test]
    fn helper_reports_unconfirmed_cleanup_alongside_the_landing_result() {
        use lock::LeaseRelease::*;

        assert_eq!(helper_result(Ok(EXIT_OK), Superseded).unwrap(), EXIT_OK);
        let error = helper_result(Ok(EXIT_OK), Unconfirmed).unwrap_err();
        assert_eq!(
            crate::cmd::exit_code_for(&error),
            crate::cmd::EXIT_NOT_READY
        );
        assert!(error.to_string().contains("lease release unconfirmed"));
        for reason in [
            "PARTIAL, comment outstanding",
            "merge accepted, not done yet (request u-9) WAIT",
            "landing interrupted by SIGTERM",
        ] {
            let error =
                helper_result(Err(NotReady(reason.into()).into()), Unconfirmed).unwrap_err();
            assert_eq!(
                crate::cmd::exit_code_for(&error),
                crate::cmd::EXIT_NOT_READY
            );
            let report = land::status_line(&error.to_string());
            assert!(report.contains("lease release unconfirmed"), "{report}");
            assert!(report.contains(reason), "{report}");
        }
    }

    #[test]
    fn landing_helper_requires_a_canonical_repository_in_its_config() {
        let mut cfg = hgl_ai_config::Config::new("test");
        cfg.github.repos = vec!["hgl-ai".into(), "hgl_spec".into(), "hgl.other".into()];
        cfg.github.gate.entry("hgraph".into()).or_default().train = true;
        for repo in ["hgl-ai", "hgl_spec", "hgl.other"] {
            assert!(authorize_repo(&cfg, repo).is_ok());
        }
        for repo in [
            "hgraph",
            "HGL-AI",
            "hhenson/hgl-ai",
            "--config",
            ".git",
            "",
            "hgl-ai\n",
        ] {
            assert!(authorize_repo(&cfg, repo).is_err(), "{repo:?}");
        }
        // A malformed name is rejected even if present in the installed list.
        cfg.github.repos.push("--config".into());
        assert!(authorize_repo(&cfg, "--config").is_err());
    }

    fn forgejo_config() -> hgl_ai_config::Config {
        let mut cfg: hgl_ai_config::Config = toml::from_str(
            r#"
host = "test"
[forge]
default_profile = "other"
[forge.profiles.other]
provider = "forgejo"
owner = "acme"
web_base = "https://other.example.test"
api_base = "https://other.example.test/api/v1"
clone_url = "https://other.example.test/{owner}/{repo}.git"
[forge.profiles.local]
provider = "forgejo"
owner = "acme"
web_base = "https://forge.example.test"
api_base = "https://forge.example.test/api/v1"
clone_url = "https://forge.example.test/{owner}/{repo}.git"
[forge.repos.alpha]
profile = "local"
[forge_install]
product = "forgejo"
lts_line = "15"
version = "15.0.12"
profile = "local"
binary = "/example/forgejo"
[forge_install.credential]
user = "lander"
role = "lander"
file = "/nonexistent/lander.token"
[github]
repos = ["alpha", "beta"]
branch_prefix = "codex/"
wrapper = "alpha"
[github.profile_tokens]
local = "/nonexistent/forgejo.token"
other = "/nonexistent/other.token"
"#,
        )
        .unwrap();
        cfg.paths.data_dir = "/nonexistent/hgl-ai-test".into();
        cfg
    }

    #[test]
    fn service_binds_only_listed_opt_ins_under_the_installed_lander() {
        let mut cfg = forgejo_config();
        assert!(service_settings(&cfg).is_err());
        cfg.github
            .gate
            .entry("alpha".into())
            .or_default()
            .lander_serves = true;
        cfg.github
            .gate
            .entry("absent".into())
            .or_default()
            .lander_serves = true;
        let (s, repos) = service_settings(&cfg).unwrap();
        assert_eq!(repos, ["alpha"]);
        assert!(s.role_credential_for("alpha").landing_token_file.is_some());
        assert!(s.role_credential_for("beta").landing_token_file.is_none());
        cfg.github.landing_via_sudo = true;
        assert!(service_settings(&cfg).is_err());
        cfg.github.landing_via_sudo = false;
        cfg.github
            .gate
            .entry("beta".into())
            .or_default()
            .lander_serves = true;
        assert!(service_settings(&cfg).is_err());
    }

    #[test]
    fn forgejo_receiver_binds_only_its_installed_lander_to_the_target() {
        let mut cfg = forgejo_config();
        assert!(cfg.github.token_file.is_none() && cfg.github.merge_token_file.is_none());
        let mut s = Settings::from_config(&cfg).unwrap();
        assert!(s.role_credential_for("alpha").landing_token_file.is_none());
        bind_landing_credentials(&cfg, &mut s, "alpha").unwrap();
        let target = s.role_credential_for("alpha");
        assert_eq!(target.token_file, Some("/nonexistent/forgejo.token".into()));
        assert_eq!(
            target.landing_token_file,
            Some("/nonexistent/lander.token".into())
        );
        assert!(bind_landing_credentials(&cfg, &mut s, "beta").is_err());
        assert!(s.role_credential_for("beta").landing_token_file.is_none());

        let check = |cfg: &hgl_ai_config::Config| {
            bind_landing_credentials(cfg, &mut Settings::from_config(cfg).unwrap(), "alpha")
        };
        cfg.github.landing_via_sudo = true;
        assert!(check(&cfg).is_err());
        cfg.github.landing_via_sudo = false;
        cfg.github.merge_token_file = Some("/nonexistent/github.token".into());
        let install = cfg.forge_install.as_mut().unwrap();
        install.credential.as_mut().unwrap().role = ForgeRole::Bridge;
        assert!(check(&cfg).is_err());
        cfg.forge_install.as_mut().unwrap().credential = None;
        assert!(check(&cfg).is_err());
    }

    #[test]
    fn pin_sync_authorizes_the_wrapper_separately() {
        let mut cfg = forgejo_config();
        cfg.github.wrapper = "wrapper".into();
        cfg.github.pins = vec![hgl_ai_config::Pin {
            path: "alpha".into(),
            repo: Some("alpha".into()),
            from: None,
            submodule: None,
        }];
        let land = || Args::parse_from(["test", "alpha", "7", HEAD]).land;
        let bind = |cfg: &hgl_ai_config::Config, operation: &Operation| {
            let mut s = Settings::from_config(cfg).unwrap();
            bind_operation_credentials(cfg, &mut s, operation)?;
            Ok::<_, anyhow::Error>(s)
        };
        let op = Operation::Land(land());
        assert!(bind(&cfg, &op).is_err(), "wrapper outside allowlist");
        cfg.github.repos.push("wrapper".into());
        assert!(bind(&cfg, &op).is_err(), "wrapper on another profile");
        let forge = cfg.forge.as_mut().unwrap();
        forge
            .repos
            .insert("wrapper".into(), forge.repos["alpha"].clone());
        let s = bind(&cfg, &op).unwrap();
        for repo in ["alpha", "wrapper"] {
            assert_eq!(
                s.role_credential_for(repo).landing_token_file,
                Some("/nonexistent/lander.token".into())
            );
        }
        cfg.github
            .gate
            .entry("alpha".into())
            .or_default()
            .lander_serves = true;
        assert!(service_settings(&cfg).is_err(), "unserved pin wrapper");
        cfg.github
            .gate
            .entry("wrapper".into())
            .or_default()
            .lander_serves = true;
        let (service, repos) = service_settings(&cfg).unwrap();
        assert_eq!(repos, ["alpha", "wrapper"]);
        assert!(
            service
                .role_credential_for("wrapper")
                .landing_token_file
                .is_some()
        );
        cfg.github.gate.get_mut("wrapper").unwrap().lander_serves = false;
        assert!(
            service_settings(&cfg).is_err(),
            "wrapper removed before its source"
        );
        assert!(s.role_credential_for("beta").landing_token_file.is_none());
        let mut no_pins = land();
        no_pins.no_pins = true;
        for operation in [Operation::Once(land().gate), Operation::Land(no_pins)] {
            let s = bind(&cfg, &operation).unwrap();
            assert!(
                s.role_credential_for("wrapper")
                    .landing_token_file
                    .is_none()
            );
        }
    }

    #[test]
    fn github_receiver_keeps_its_dedicated_credentials() {
        let mut cfg = hgl_ai_config::Config::new("test");
        cfg.paths.data_dir = "/nonexistent/hgl-ai-test".into();
        cfg.github.repos = vec!["alpha".into()];
        let check = |cfg: &hgl_ai_config::Config| {
            bind_landing_credentials(cfg, &mut Settings::from_config(cfg).unwrap(), "alpha")
        };
        assert!(check(&cfg).is_err());
        cfg.github.merge_token_file = Some("/nonexistent/merge.token".into());
        assert!(check(&cfg).is_err());
        cfg.github.token_file = Some("/nonexistent/github.token".into());
        check(&cfg).unwrap();
        cfg.github
            .gate
            .entry("alpha".into())
            .or_default()
            .lander_serves = true;
        assert!(
            service_settings(&cfg)
                .err()
                .unwrap()
                .to_string()
                .contains("GitHub")
        );
        check(&cfg).unwrap();
        cfg.github.landing_via_sudo = true;
        assert!(check(&cfg).is_err());
    }

    #[test]
    fn delegated_requests_pin_target_and_reject_gate_overrides() {
        let repo = "hgl_spec";
        let decode_body = |v: &Value| decode(v.to_string().as_bytes(), repo, 7, HEAD, MAIN);
        for once in [true, false] {
            let body = request(repo, once);
            assert!(decode_body(&body).unwrap().json);
            let gate = if once {
                "/operation/Once"
            } else {
                "/operation/Land/gate"
            };
            for (key, value) in [
                ("pr", json!(8)),
                ("repo", json!("hgl-ai")),
                ("head", json!(MAIN)),
                ("closes", json!(7)),
                ("triaged", json!(true)),
                ("hygiene_read", json!(true)),
                ("dry_run", json!(true)),
                ("config", json!("private-marker")),
            ] {
                let mut invalid = body.clone();
                invalid.pointer_mut(gate).unwrap()[key] = value;
                let err = decode_body(&invalid).err().unwrap();
                assert!(!err.to_string().contains("private-marker"));
            }
        }
        let body = request(repo, true).to_string();
        for (repo, pr, head, main) in [
            ("hgl-ai", 7, HEAD, MAIN),
            (repo, 0, HEAD, MAIN),
            (repo, 7, "--config", MAIN),
            (repo, 7, HEAD, "origin/main"),
        ] {
            assert!(decode(body.as_bytes(), repo, pr, head, main).is_err());
        }
        let oversized = vec![b'x'; REQUEST_LIMIT + 1];
        assert_eq!(
            decode(&oversized[..], repo, 7, HEAD, MAIN)
                .err()
                .unwrap()
                .to_string(),
            "landing options exceed size limit"
        );
    }

    #[tokio::test]
    #[cfg(feature = "integration-tests")]
    async fn client_sends_term_and_reaps_child_after_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.current_dir(dir.path())
            .args([
                "-c",
                "trap 'echo done > released; exit 0' TERM; while :; do sleep 0.1; done",
            ])
            .stdin(Stdio::piped())
            .kill_on_drop(true);
        let result = supervise_client(cmd, b"{}", Duration::from_secs(1)).await;
        assert!(result.unwrap_err().is::<NotReady>());
        assert!(
            dir.path().join("released").is_file(),
            "child finished TERM cleanup"
        );
    }

    #[test]
    fn stale_recovery_uses_the_same_repo_for_local_and_delegated_commands() {
        for (name, expected) in [("HGL-AI", "hgl-ai"), ("Hgl_Spec", "hgl_spec")] {
            let cli = crate::Cli::try_parse_from([
                "hgl-ai",
                "gh",
                "release-stale-land",
                name,
                "--dry-run",
            ])
            .unwrap();
            let crate::Command::Gh(args) = cli.command else {
                panic!("expected gh")
            };
            let Cmd::ReleaseStaleLand { repo, dry_run } = *args.cmd else {
                panic!("expected stale recovery")
            };
            assert_eq!(repo, expected);
            let cmd = stale_helper_command(&repo, dry_run, true, "landing_fixture").unwrap();
            assert_eq!(
                cmd.as_std().get_args().collect::<Vec<_>>(),
                [
                    "-n",
                    "-u",
                    "landing_fixture",
                    "--",
                    HELPER,
                    "--release-stale",
                    expected,
                    "check",
                    "json"
                ]
            );
        }
        assert!(stale_helper_command("owner/repo", false, false, "landing_fixture").is_err());
    }

    #[test]
    fn review_helper_receipt_must_match_the_request() {
        let request = PrRecipe {
            repo: "demo".into(),
            source_repo: None,
            pr: 7,
            head: HEAD.into(),
        };
        let receipt = format!("review-recipe.demo revision 42 (#7 at {HEAD})\n");
        assert_eq!(review_revision(&request, receipt.as_bytes()), Some(42));
        for wrong in [
            receipt.replace(HEAD, MAIN),
            receipt.replace("#7", "#8"),
            receipt.replace("demo", "other"),
            receipt.replace("42", "0"),
            receipt.repeat(2),
        ] {
            assert_eq!(review_revision(&request, wrong.as_bytes()), None);
        }
    }

    #[test]
    fn a_review_recipe_request_can_name_a_separate_recipe_source() {
        let mut request = hgl_ai_gh::review_recipe::PrRecipe {
            repo: "hgl-ai".into(),
            source_repo: None,
            pr: 1550,
            head: HEAD.into(),
        };
        let seat = hgl_ai_proto::Seat::new("controller").unwrap();
        let cmd = review_recipe_helper("landing_fixture", &request, &seat);
        assert_eq!(
            cmd.as_std().get_args().collect::<Vec<_>>(),
            [
                "-n",
                "-u",
                "landing_fixture",
                "--",
                HELPER,
                "--review-recipe",
                "hgl-ai",
                "1550",
                HEAD,
                "controller"
            ]
        );
        request.repo = "hgl_jetbrains_plugin".into();
        request.source_repo = Some("hgl-ai".into());
        let cmd = review_recipe_helper("landing_fixture", &request, &seat);
        assert_eq!(
            cmd.as_std().get_args().skip(5).collect::<Vec<_>>(),
            [
                "--review-recipe",
                "hgl_jetbrains_plugin",
                "1550",
                HEAD,
                "controller",
                "hgl-ai"
            ]
        );
    }

    #[test]
    #[cfg(feature = "integration-tests")]
    fn stale_recovery_requires_a_dead_positive_local_pid() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        let holder = format!("fixture pid {pid} (land hgl-ai#7) id match");
        assert!(dead_local_landing(&holder, "fixture", "match"));
        assert!(!dead_local_landing(&holder, "fixture", "another"));
        assert!(!dead_local_landing(&holder, "other", "match"));
        assert!(!dead_local_landing(
            holder.trim_end_matches(" id match"),
            "fixture",
            "match"
        ));
        for invalid in ["0", "-1", "4294967295", "garbage"] {
            assert!(!dead_local_landing(
                &format!("fixture pid {invalid} (land) id match"),
                "fixture",
                "match"
            ));
        }
    }

    #[test]
    fn helper_status_is_bounded_redacted_and_single_line() {
        let line = land::status_line(&format!(
            "oops\n\x1b[2J token=private-marker {}",
            "x".repeat(550)
        ));
        assert!(!line.contains("private-marker"));
        assert!(!line.contains(char::is_control));
        assert_eq!(line.len(), 512);
    }

    #[test]
    fn train_front_reports_refusals_without_raw_github_output() {
        use hgl_ai_gh::Error;
        let error = front_error(Error::LandingStopped(
            "front moved\n token=private-marker".into(),
        ));
        assert_eq!(
            crate::cmd::exit_code_for(&error),
            crate::cmd::EXIT_NOT_READY
        );
        assert!(error.to_string().contains("front moved"));
        assert!(!error.to_string().contains("private-marker"));
        for raw in [
            Error::Command {
                args: "private-marker".into(),
                msg: "private-marker".into(),
                http_status: None,
            },
            Error::Response {
                what: "private-marker".into(),
                msg: "private-marker".into(),
            },
        ] {
            assert!(!front_error(raw).to_string().contains("private-marker"));
        }
    }

    #[test]
    fn delegated_train_front_pins_main_and_accepts_only_the_target() {
        let body = json!({"operation": {"TrainFront": {
            "repo": "hgl_spec", "pr": 7, "head": HEAD, "main": MAIN, "revision": 42
        }}, "json": false});
        let parse = |value: &Value| decode(value.to_string().as_bytes(), "hgl_spec", 7, HEAD, MAIN);
        assert!(parse(&body).is_ok());
        for (key, value) in [
            ("pr", json!(8)),
            ("head", json!(MAIN)),
            ("main", json!(HEAD)),
            ("repo", json!("hgl-ai")),
            ("triaged", json!(true)),
            ("what", json!("private-marker")),
        ] {
            let mut invalid = body.clone();
            invalid["operation"]["TrainFront"][key] = value;
            assert!(
                !parse(&invalid)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("private-marker")
            );
        }
    }

    #[test]
    #[cfg(feature = "integration-tests")]
    fn installed_helper_executes_only_fixed_command_with_clean_environment() {
        use std::process::Command;
        let script = include_str!("../../../../../packaging/hgl-approve-and-merge");
        // Give the helper a fixture account database and observe the installed binary's inputs.
        let probe = r#"/bin/sh -c 'test "$PWD" = / && test "$HOME" = /fixture/landing-home &&
            test -z "${HGL_AI_SEAT-}${GH_CONFIG_DIR-}${HTTPS_PROXY-}${HGL_AI_CONFIG-}${SSL_CERT_FILE-}${HGL_AI_RECIPE_SOURCE_CONFIG-}" &&
            printf "%s\n" "$@"' capture"#;
        let script = script
            .replace(
                "export PATH LC_ALL=C",
                r#"export PATH LC_ALL=C
                id() { test "$1" = -un && echo fixture_lander; }
                uname() { echo Darwin; }
                dscl() {
                    test "$*" = '. -read /Users/fixture_lander NFSHomeDirectory' &&
                        echo 'NFSHomeDirectory: /fixture/landing-home'
                }"#,
            )
            .replace(
                "/usr/local/bin/hgl-ai --config",
                &format!("{probe} --config"),
            );
        let run = |args: &[&str]| {
            Command::new("/bin/sh")
                .args(["-c", &script, "helper"])
                .args(args)
                .env("HOME", "/caller/supplied-home")
                .env("HGL_AI_SEAT", "caller")
                .env("GH_CONFIG_DIR", "caller")
                .env("HTTPS_PROXY", "caller")
                .env("HGL_AI_CONFIG", "caller")
                .env("SSL_CERT_FILE", "caller")
                .env("HGL_AI_RECIPE_SOURCE_CONFIG", "caller")
                .output()
                .unwrap()
        };
        let out = run(&["hgl_spec", "7", HEAD, MAIN]);
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            [
                "--config",
                "/etc/hgl-ai/landing.toml",
                "gh",
                "approve-and-merge",
                "hgl_spec",
                "7",
                HEAD,
                MAIN
            ]
        );
        let out = run(&["--release-stale", "hgl_spec", "check", "json"]);
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            [
                "--config",
                "/etc/hgl-ai/landing.toml",
                "--json",
                "gh",
                "release-stale-local",
                "hgl_spec",
                "--dry-run"
            ]
        );
        let out = run(&["--release-stale", "hgl_spec", "release", "text"]);
        assert!(out.status.success());
        assert!(
            String::from_utf8(out.stdout)
                .unwrap()
                .ends_with("gh\nrelease-stale-local\nhgl_spec\n")
        );
        let out = run(&["--check-train", "demo"]);
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            "--config\n/etc/hgl-ai/landing.toml\ngh\ncheck-train-local\ndemo\n"
        );
        // hgl-ai#1550: only a review import, from the forge, with the recorded seat.
        let out = run(&["--review-recipe", "hgl-ai", "1550", HEAD, "controller"]);
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            [
                "--config",
                "/etc/hgl-ai/landing.toml",
                "build",
                "recipe",
                "import",
                "--review",
                "--repo",
                "hgl-ai",
                "--pr",
                "1550",
                "--head",
                HEAD,
                "--imported-by",
                "controller"
            ]
        );
        let out = run(&[
            "--review-recipe",
            "hgl_jetbrains_plugin",
            "1550",
            HEAD,
            "controller",
            "hgl-ai",
        ]);
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            [
                "--config",
                "/etc/hgl-ai/landing.toml",
                "build",
                "recipe",
                "import",
                "--review",
                "--repo",
                "hgl_jetbrains_plugin",
                "--pr",
                "1550",
                "--head",
                HEAD,
                "--imported-by",
                "controller",
                "--source-repo",
                "hgl-ai"
            ]
        );
        let short = &HEAD[..12];
        let upper = "A".repeat(40);
        let long_seat = "w".repeat(33);
        for args in [
            vec!["--review-recipe", "hgl-ai", "1550", HEAD],
            vec![
                "--review-recipe",
                "hgl-ai",
                "1550",
                HEAD,
                "controller",
                "--config",
            ],
            vec![
                "--review-recipe",
                "hgl-ai",
                "1550",
                HEAD,
                "controller",
                "owner/repo",
            ],
            vec!["--review-recipe", "hgl-ai", "1550", HEAD, "controller", ""],
            vec![
                "--review-recipe",
                "hgl-ai",
                "1550",
                HEAD,
                "controller",
                "other",
                "extra",
            ],
            vec!["--review-recipe", "--config", "1550", HEAD, "controller"],
            vec!["--review-recipe", "hgl-ai", "0", HEAD, "controller"],
            vec!["--review-recipe", "hgl-ai", "01", HEAD, "controller"],
            vec!["--review-recipe", "hgl-ai", "--pr", HEAD, "controller"],
            vec![
                "--review-recipe",
                "hgl-ai",
                "1234567890123",
                HEAD,
                "controller",
            ],
            vec!["--review-recipe", "hgl-ai", "1550", short, "controller"],
            vec!["--review-recipe", "hgl-ai", "1550", &upper, "controller"],
            vec!["--review-recipe", "hgl-ai", "1550", HEAD, "--config"],
            vec!["--review-recipe", "hgl-ai", "1550", HEAD, "Controller"],
            vec!["--review-recipe", "hgl-ai", "1550", HEAD, "_w1"],
            vec!["--review-recipe", "hgl-ai", "1550", HEAD, &long_seat],
        ] {
            let out = run(&args);
            assert_eq!(out.status.code(), Some(2), "{args:?}");
            assert!(out.stdout.is_empty() && out.stderr.is_empty());
        }
        for args in [
            vec!["--check-train", "--config"],
            vec!["--check-train", "demo", "other"],
            vec!["--release-stale", "hgl_spec", "release", "--config"],
            vec!["--release-stale", "hgl_spec", "other", "text"],
            vec!["--release-stale", "hgl_spec", "check", "text", "other"],
            vec!["--release-stale", "owner/repo", "check", "text"],
            vec!["owner/repo", "7", HEAD, MAIN],
            vec!["--config", "7", HEAD, MAIN],
            vec![".git", "7", HEAD, MAIN],
            vec!["HGL-AI", "7", HEAD, MAIN],
            vec!["hgl-ai", "0", HEAD, MAIN],
            vec!["hgl-ai", "--config", HEAD, MAIN],
            vec!["hgl-ai", "7", HEAD, "HEAD"],
            vec!["hgl-ai", "7", HEAD, MAIN, "--config"],
        ] {
            let out = run(&args);
            assert_eq!(out.status.code(), Some(2));
            assert!(out.stdout.is_empty() && out.stderr.is_empty());
        }
    }
}
