//! `hgl-ai bridge run [--seat NAME ...]`: the bridge daemon (docs/design.md §2, §4).

use std::ffi::OsString;
use std::sync::Arc;
use std::time::Duration;

use hgl_ai_bridge::{Bridge, Deps, IssueTitle, Options, RunState, Statvfs};
use hgl_ai_bus::Bus;
use hgl_ai_config::Config;
use hgl_ai_gh::exec::{self, Gh, GhCli, GhLaunch};
use hgl_ai_proto::Seat;
use hgl_ai_tree::{Git, Trees};
use tokio::sync::watch;
use tokio::time::Instant;

use super::{Ctx, EXIT_OK};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Serve this host's seats. SIGHUP drains them for a replacement bridge.
    Run(RunArgs),
    /// Show the fleet's bridges, their seats and any handover in progress.
    Status,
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
    /// Record the installed macOS bridge's sign-in checks for doctor.
    #[arg(long, hide = true)]
    record_sign_in: bool,
    /// Validate the installed macOS seat profile before serving.
    #[arg(long, hide = true)]
    require_seatbelt: bool,
    /// Wait for systemd's readiness handshake when started as its managed unit.
    #[arg(long, hide = true)]
    systemd_notify: bool,
}

fn handover_timeout(s: &str) -> Result<Duration, String> {
    hgl_ai_config::parse_duration(s)
        .filter(|d| !d.is_zero() && Instant::now().checked_add(*d).is_some())
        .ok_or_else(|| "expected a positive duration such as 30s or 2h".into())
}

pub async fn run(ctx: &Ctx, args: Args, notify_socket: Option<OsString>) -> anyhow::Result<i32> {
    match args.cmd {
        Cmd::Run(a) => Box::pin(serve(ctx, a, notify_socket)).await,
        Cmd::Status => super::state::hosts(ctx).await,
    }
}

async fn serve(ctx: &Ctx, a: RunArgs, notify_socket: Option<OsString>) -> anyhow::Result<i32> {
    let _config = super::client::relabel::guard_client(ctx)?;
    if a.require_seatbelt {
        hgl_ai_seatbelt::probe::require(hgl_ai_seatbelt::Role::Seat)?;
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
        let (tx, rx) = watch::channel(false);
        tokio::spawn(async move {
            shutdown_signal().await;
            tx.send_replace(true);
        });
        hgl_ai_bridge::precheck::serve(cfg, host, mailbox, rx).await?;
        return Ok(EXIT_OK);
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
    let cfg = ctx.load_config()?;
    super::client::require_legacy_mode(&cfg)?;
    let timeout = a.handover_timeout.unwrap_or_else(|| cfg.turn_timeout());
    let control = if a.seats.iter().any(Seat::is_screen) {
        None
    } else {
        Some(bridge_signals(timeout)?)
    };
    let screen = if a.seats.iter().any(Seat::is_screen) {
        anyhow::ensure!(
            a.seats == [Seat::screen()],
            "the screen runs as its own bridge service"
        );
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
        Some((Bus::connect_configured(&cfg, cred).await?, controller))
    } else {
        None
    };
    let mut bus = Bus::connect(&cfg).await?;
    if screen.is_none() {
        let serves_headless = if a.seats.is_empty() {
            cfg.default_bridge_seats().any(|s| s.headless)
        } else {
            a.seats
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
            bus = bus.with_release_credential(&cfg.hub.url, cred).await?;
        }
    }
    let trees = Trees::new(&cfg, Git::default())?;
    let deps = Deps {
        closed: Arc::new(super::tree::GhClosed::new(&cfg, GhLaunch::Unattended)),
        pr: Arc::new(super::tree::GhClosed::new(&cfg, GhLaunch::Unattended)),
        title: Arc::new(GhTitle::new(&cfg)),
        disk: Arc::new(Statvfs),
    };
    let mut opts = Options::from_config(&cfg);
    opts.require_seatbelt = a.require_seatbelt;
    opts.config_path = Some(ctx.config_path()?);
    let bridge = Bridge::new(cfg, bus, trees, deps, opts);
    if let Some((screen, controller)) = screen {
        let (tx, rx) = watch::channel(false);
        tokio::spawn(async move {
            shutdown_signal().await;
            let _ = tx.send(true);
        });
        bridge.run_screen(screen, controller, rx).await?;
    } else {
        let control = control.expect("seat bridge signals");
        if a.record_sign_in {
            let sys = super::server::real_system(ctx)?;
            let seats = bridge.select(&a.seats)?;
            if let Err(e) = hgl_ai_install::doctor::record_bridge_sign_in(&sys, &seats) {
                tracing::warn!(error = %e, "cannot record bridge sign-in for doctor");
            }
        }
        if let Some(socket) = notify_socket {
            let empty = bridge.select(&a.seats)?.is_empty();
            // The manager can hand over only after the replacement has a hub
            // connection and has installed its signal handlers.
            notify_ready(&socket)?;
            if empty {
                // Client installation starts the unit before the user adds seats.
                tracing::info!("no seats configured; waiting for a service restart or handover");
                let mut control = control;
                let _ = control.wait_for(|state| *state != RunState::Serving).await;
                return Ok(EXIT_OK);
            }
        }
        bridge.run(&a.seats, control).await?;
    }
    Ok(EXIT_OK)
}

#[cfg(not(target_os = "linux"))]
fn notify_ready(_: &std::ffi::OsStr) -> std::io::Result<()> {
    Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
}

#[cfg(target_os = "linux")]
fn notify_ready(socket: &std::ffi::OsStr) -> std::io::Result<()> {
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

fn bridge_signals(timeout: Duration) -> std::io::Result<watch::Receiver<RunState>> {
    #[cfg(unix)]
    let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    let (tx, rx) = watch::channel(RunState::Serving);
    tokio::spawn(async move {
        let shutdown = shutdown_signal();
        tokio::pin!(shutdown);
        #[cfg(unix)]
        tokio::select! {
            _ = &mut shutdown => {}
            _ = hup.recv() => {
                let now = Instant::now();
                let deadline = now.checked_add(timeout).unwrap_or(now);
                tx.send_replace(RunState::Handover(deadline));
                tracing::info!(?timeout, "handover requested; draining seats");
                shutdown.await;
            }
        }
        #[cfg(not(unix))]
        shutdown.await;
        tracing::info!("stopping: finishing running turns within the grace");
        tx.send_replace(RunState::Shutdown);
    });
    Ok(rx)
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

/// An issue's title from GitHub REST on [`GhCli`]: bounded by [`TITLE_TIMEOUT`],
/// no prompt, and `[github] token_file` as every other `gh` call. Called on a blocking
/// thread of the bridge's runtime.
pub struct GhTitle {
    gh: std::result::Result<GhCli, String>,
    owner: String,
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
            owner: cfg.github.owner.clone(),
            rt: tokio::runtime::Handle::current(),
        }
    }
}

impl IssueTitle for GhTitle {
    fn issue_title(&self, repo: &str, issue: u64) -> std::result::Result<String, String> {
        let gh = self.gh.as_ref().map_err(Clone::clone)?;
        self.rt.block_on(issue_title(gh, &self.owner, repo, issue))
    }

    fn branch_merged(&self, repo: &str, branch: &str) -> std::result::Result<bool, String> {
        let gh = self.gh.as_ref().map_err(Clone::clone)?;
        self.rt
            .block_on(merged_branch(gh, &self.owner, repo, branch))
    }

    fn task_branch_head(
        &self,
        repo: &str,
        issue: u64,
        branch: &str,
    ) -> std::result::Result<Option<String>, String> {
        let gh = self.gh.as_ref().map_err(Clone::clone)?;
        self.rt
            .block_on(task_branch_head(gh, &self.owner, repo, issue, branch))
    }

    fn task_pr(
        &self,
        repo: &str,
        issue: u64,
    ) -> std::result::Result<Option<(String, String)>, String> {
        let gh = self.gh.as_ref().map_err(Clone::clone)?;
        self.rt.block_on(task_pr(gh, &self.owner, repo, issue))
    }

    fn open_branch_head(
        &self,
        repo: &str,
        branch: &str,
    ) -> std::result::Result<Option<String>, String> {
        let gh = self.gh.as_ref().map_err(Clone::clone)?;
        self.rt
            .block_on(branch_pr_head(gh, &self.owner, repo, branch, "open", None))
    }
}

async fn task_pr<G: Gh>(
    gh: &G,
    owner: &str,
    repo: &str,
    issue: u64,
) -> std::result::Result<Option<(String, String)>, String> {
    let path = format!("repos/{owner}/{repo}/issues/{issue}");
    let record = exec::get(gh, &path)
        .await
        .map_err(|_| "issue lookup failed".to_string())?;
    if record.get("number").and_then(|v| v.as_u64()) != Some(issue)
        || !matches!(
            record.get("state").and_then(|v| v.as_str()),
            Some("open" | "closed")
        )
    {
        return Err("invalid issue response".into());
    }
    if record.get("pull_request").is_none() {
        return Ok(None);
    }
    let path = format!("repos/{owner}/{repo}/pulls/{issue}");
    let pr = exec::get(gh, &path)
        .await
        .map_err(|_| "PR lookup failed".to_string())?;
    if pr.get("state").and_then(|v| v.as_str()) != Some("open") {
        return Ok(None);
    }
    let source = pr
        .pointer("/head/repo/full_name")
        .and_then(|v| v.as_str())
        .ok_or("invalid PR response")?;
    if !source.eq_ignore_ascii_case(&format!("{owner}/{repo}")) {
        return Ok(None);
    }
    let branch = pr
        .pointer("/head/ref")
        .and_then(|v| v.as_str())
        .ok_or("invalid PR response")?;
    let head = pr
        .pointer("/head/sha")
        .and_then(|v| v.as_str())
        .ok_or("invalid PR response")?;
    hgl_ai_proto::check_branch(branch).map_err(|_| "invalid PR response")?;
    hgl_ai_proto::check_head(head).map_err(|_| "invalid PR response")?;
    Ok(Some((branch.to_string(), head.to_string())))
}

async fn task_branch_head<G: Gh>(
    gh: &G,
    owner: &str,
    repo: &str,
    issue: u64,
    branch: &str,
) -> std::result::Result<Option<String>, String> {
    branch_pr_head(gh, owner, repo, branch, "open", Some(issue)).await
}

fn body_names_task(body: &str, owner: &str, repo: &str, issue: u64) -> bool {
    let short = format!("#{issue}");
    let full = format!("{owner}/{repo}#{issue}");
    body.lines().any(|line| {
        let lower = line.trim().to_ascii_lowercase();
        let Some(rest) = lower.strip_prefix("part of ") else {
            return false;
        };
        let reference = rest
            .split_whitespace()
            .next()
            .unwrap_or("")
            .trim_end_matches(['.', ',', ';', ')']);
        reference == short || reference.eq_ignore_ascii_case(&full)
    })
}

async fn pr_closes_issue<G: Gh>(
    gh: &G,
    owner: &str,
    repo: &str,
    number: u64,
    issue: u64,
) -> std::result::Result<bool, String> {
    let query = "query SeatClosingIssues($owner:String!,$repo:String!){rateLimit{cost remaining resetAt limit} repository(owner:$owner,name:$repo){pullRequest(number:NUMBER){closingIssuesReferences(first:100){nodes{number repository{nameWithOwner}} pageInfo{hasNextPage}}}}}".replace("NUMBER", &number.to_string());
    let vars = [("owner", owner.to_owned()), ("repo", repo.to_owned())];
    let pages = exec::graphql(gh, &query, &vars, false)
        .await
        .map_err(|_| "PR issue lookup failed".to_string())?;
    let data = &pages[0];
    let refs = data
        .pointer("/data/repository/pullRequest/closingIssuesReferences")
        .ok_or("invalid PR response")?;
    if refs
        .pointer("/pageInfo/hasNextPage")
        .and_then(|v| v.as_bool())
        != Some(false)
    {
        return Err("incomplete PR issue response".into());
    }
    let nodes = refs
        .get("nodes")
        .and_then(|v| v.as_array())
        .ok_or("invalid PR response")?;
    Ok(nodes.iter().any(|node| {
        node.get("number").and_then(|v| v.as_u64()) == Some(issue)
            && node
                .pointer("/repository/nameWithOwner")
                .and_then(|v| v.as_str())
                .is_some_and(|name| name.eq_ignore_ascii_case(&format!("{owner}/{repo}")))
    }))
}

/// Check the exact head branch against merged PRs, failing closed on malformed output.
pub async fn merged_branch<G: Gh>(
    gh: &G,
    owner: &str,
    repo: &str,
    branch: &str,
) -> std::result::Result<bool, String> {
    Ok(branch_pr_head(gh, owner, repo, branch, "closed", None)
        .await?
        .is_some())
}

async fn branch_pr_head<G: Gh>(
    gh: &G,
    owner: &str,
    repo: &str,
    branch: &str,
    state: &str,
    issue: Option<u64>,
) -> std::result::Result<Option<String>, String> {
    let slug = format!("{owner}/{repo}");
    // A plain GET with every value percent-encoded (the head ref is untrusted), so the
    // runner can revalidate it with an ETag: a retried assignment re-reads it for free.
    let path = format!(
        "repos/{slug}/pulls?head={}&state={}&per_page=100",
        percent_encode(&format!("{owner}:{branch}")),
        percent_encode(state)
    );
    let out = exec::text(gh, vec!["api".to_string(), path])
        .await
        .map_err(|_| "PR lookup failed".to_string())?;
    let pulls: Vec<serde_json::Value> =
        serde_json::from_str(&out).map_err(|_| "invalid PR response".to_string())?;
    // A truncated response cannot prove absence.
    if pulls.len() >= 100 {
        return Err("too many matching PRs".into());
    }
    let mut found = None;
    for pull in pulls {
        if state == "closed" {
            match pull.get("merged_at") {
                Some(serde_json::Value::Null) => continue,
                Some(serde_json::Value::String(at)) if !at.is_empty() => {}
                _ => return Err("invalid PR response".into()),
            }
        }
        let field = |path| {
            pull.pointer(path)
                .and_then(|v| v.as_str())
                .ok_or("invalid PR response")
        };
        if field("/head/ref")? == branch
            && field("/head/repo/full_name")?.eq_ignore_ascii_case(&slug)
        {
            if let Some(issue) = issue {
                let number = pull["number"].as_u64().ok_or("invalid PR response")?;
                if number != issue
                    && !body_names_task(pull["body"].as_str().unwrap_or(""), owner, repo, issue)
                    && !pr_closes_issue(gh, owner, repo, number, issue).await?
                {
                    continue;
                }
            }
            let head = field("/head/sha")?;
            hgl_ai_proto::check_head(head).map_err(|_| "invalid PR response")?;
            if found.is_some() && state == "open" {
                return Err("multiple matching PRs".into());
            }
            found = Some(head.to_string());
        }
    }
    Ok(found)
}

/// `value` for a URL query: everything but unreserved characters as `%XX`.
fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Read the issue title through REST during task startup.
pub async fn issue_title<G: Gh>(
    gh: &G,
    owner: &str,
    repo: &str,
    issue: u64,
) -> std::result::Result<String, String> {
    exec::get(gh, &format!("repos/{owner}/{repo}/issues/{issue}"))
        .await
        .map_err(|e| e.to_string())?
        .get("title")
        .and_then(|t| t.as_str())
        .map(String::from)
        .ok_or_else(|| format!("issue {issue}: no title"))
}

#[cfg(test)]
mod tests {
    use super::*;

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
    async fn merged_branch_lookup_fails_closed_and_redacts_errors() {
        let d = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            d.path(),
            r#"echo '[{"merged_at":"2026-01-01T00:00:00Z","head":{"ref":"codex/q328-old","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","repo":{"full_name":"o/r"}}}]'"#,
        );
        assert!(
            merged_branch(&gh, "o", "r", "codex/q328-old")
                .await
                .unwrap()
        );
        let args = std::fs::read_to_string(d.path().join("args")).unwrap();
        assert!(
            args.contains("repos/o/r/pulls?head=o%3Acodex%2Fq328-old&state=closed&per_page=100\n")
        );
        assert!(!args.contains("-X"));
        // An untrusted ref cannot add a parameter or end the query.
        assert_eq!(
            percent_encode("o:a&state=x#y z"),
            "o%3Aa%26state%3Dx%23y%20z"
        );
        let closed = fake_gh(d.path(), r#"echo '[{"merged_at":null}]'"#);
        assert!(
            !merged_branch(&closed, "o", "r", "codex/q328-old")
                .await
                .unwrap()
        );
        let missing = fake_gh(d.path(), r#"echo '[{}]'"#);
        assert!(
            merged_branch(&missing, "o", "r", "codex/q328-old")
                .await
                .is_err()
        );
        let gh = fake_gh(d.path(), "echo secret-token >&2; exit 1");
        assert!(
            !merged_branch(&gh, "o", "r", "codex/q328-old")
                .await
                .unwrap_err()
                .contains("secret-token")
        );
        let gh = fake_gh(d.path(), "echo invalid");
        assert!(
            merged_branch(&gh, "o", "r", "codex/q328-old")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn reused_branch_with_multiple_merged_prs_is_merged() {
        let d = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            d.path(),
            r#"echo '[{"merged_at":"2026-01-01T00:00:00Z","head":{"ref":"codex/q328-old","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","repo":{"full_name":"o/r"}}},{"merged_at":"2026-01-01T00:00:00Z","head":{"ref":"codex/q328-old","sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","repo":{"full_name":"o/r"}}}]'"#,
        );
        assert!(
            merged_branch(&gh, "o", "r", "codex/q328-old")
                .await
                .unwrap()
        );
        assert!(
            branch_pr_head(&gh, "o", "r", "codex/q328-old", "open", None)
                .await
                .is_err()
        );
    }

    #[test]
    fn part_of_requires_the_exact_issue_and_repository() {
        assert!(body_names_task("Part of #283.", "o", "r", 283));
        assert!(body_names_task("Part of o/r#283", "o", "r", 283));
        assert!(!body_names_task("Part of other/r#283", "o", "r", 283));
        assert!(!body_names_task("Part of #2831", "o", "r", 283));
        assert!(!body_names_task("not part of #283", "o", "r", 283));
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn task_branch_requires_the_named_open_pr_or_linked_issue() {
        let d = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            d.path(),
            r#"case "$*" in
          */pulls*) echo '[{"number":41,"merged_at":null,"head":{"ref":"claude/spec-place-assignment","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","repo":{"full_name":"o/r"}},"body":"Part of #283."}]';;
          *graphql*) echo '{"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}}}';;
          *) exit 1;; esac"#,
        );
        let branch = "claude/spec-place-assignment";
        assert_eq!(
            task_branch_head(&gh, "o", "r", 283, branch).await.unwrap(),
            Some("a".repeat(40))
        );
        assert_eq!(
            task_branch_head(&gh, "o", "r", 41, branch).await.unwrap(),
            Some("a".repeat(40))
        );
        assert_eq!(
            task_branch_head(&gh, "o", "r", 999, branch).await.unwrap(),
            None
        );
        assert_eq!(
            task_branch_head(&gh, "o", "r", 283, "other").await.unwrap(),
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
        assert!(pr_closes_issue(&gh, "o", "r", 41, 283).await.unwrap());
        assert!(!pr_closes_issue(&gh, "o", "other", 41, 283).await.unwrap());
        assert!(!pr_closes_issue(&gh, "o", "r", 41, 284).await.unwrap());
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn task_pr_identifies_same_repository_open_pr_head() {
        let d = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            d.path(),
            r#"case "$*" in
          */issues/*) echo '{"number":41,"state":"open","pull_request":{}}';;
          */pulls/*) echo '{"state":"open","head":{"ref":"claude/spec-place-assignment","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","repo":{"full_name":"o/r"}}}';;
          *) exit 1;; esac"#,
        );
        assert_eq!(
            task_pr(&gh, "o", "r", 41).await.unwrap(),
            Some(("claude/spec-place-assignment".into(), "a".repeat(40)))
        );
        assert_eq!(task_pr(&gh, "other", "r", 41).await.unwrap(), None);
    }

    #[tokio::test]
    async fn open_branch_head_requires_exact_branch_and_source_repository() {
        let d = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            d.path(),
            r#"echo '[{"merged_at":null,"head":{"ref":"codex/q231-new","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","repo":{"full_name":"foreign/r"}}}]'"#,
        );
        assert_eq!(
            branch_pr_head(&gh, "o", "r", "codex/q231-new", "open", None)
                .await
                .unwrap(),
            None
        );
        let gh = fake_gh(
            d.path(),
            r#"echo '[{"merged_at":null,"head":{"ref":"codex/q231-new","sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","repo":{"full_name":"o/r"}}}]'"#,
        );
        assert_eq!(
            branch_pr_head(&gh, "o", "r", "codex/q231-new", "open", None)
                .await
                .unwrap(),
            Some("a".repeat(40))
        );
        assert_eq!(
            branch_pr_head(&gh, "o", "r", "codex/q231-other", "open", None)
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn the_title_from_the_rest_issue() {
        let d = tempfile::tempdir().unwrap();
        let gh = fake_gh(d.path(), r#"echo '{"title":"[T; N] array literals"}'"#);
        assert_eq!(
            issue_title(&gh, "o", "hgl-ai", 27).await.unwrap(),
            "[T; N] array literals"
        );
        let args = std::fs::read_to_string(d.path().join("args")).unwrap();
        assert_eq!(
            args.lines().collect::<Vec<_>>(),
            [
                "api",
                "--hostname",
                "github.com",
                "--include",
                "repos/o/hgl-ai/issues/27"
            ]
        );
        let env = std::fs::read_to_string(d.path().join("env")).unwrap();
        assert_eq!(env.trim(), "prompt=1 token=t0k");
    }

    #[tokio::test]
    async fn a_failed_gh_gives_its_stderr() {
        let d = tempfile::tempdir().unwrap();
        let gh = fake_gh(
            d.path(),
            "echo 'GraphQL: Could not resolve to an Issue with the number of 27.' >&2; exit 1",
        );
        let why = issue_title(&gh, "o", "hgl-ai", 27).await.unwrap_err();
        assert!(why.contains("Could not resolve to an Issue"), "{why}");
    }

    #[tokio::test]
    async fn bad_json_and_a_missing_title_are_reasons() {
        let d = tempfile::tempdir().unwrap();
        let gh = fake_gh(d.path(), "echo 'not json'");
        let why = issue_title(&gh, "o", "r", 1).await.unwrap_err();
        assert!(why.contains("repos/o/r/issues/1"), "{why}");
        let gh = fake_gh(d.path(), r#"echo '{"title":7}'"#);
        let why = issue_title(&gh, "o", "r", 1).await.unwrap_err();
        assert!(why.contains("no title"), "{why}");
    }

    #[tokio::test]
    async fn a_gh_that_hangs_times_out() {
        let d = tempfile::tempdir().unwrap();
        let mut gh = fake_gh(d.path(), "exec sleep 30");
        gh.timeout = Duration::from_millis(200);
        let start = std::time::Instant::now();
        let why = issue_title(&gh, "o", "r", 1).await.unwrap_err();
        assert!(why.contains("no answer"), "{why}");
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    /// The bridge calls it on a blocking thread of its runtime; an unreadable token file
    /// fails the lookup, not the bridge.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_blocking_lookup_and_a_bad_token_file() {
        let d = tempfile::tempdir().unwrap();
        let t = GhTitle {
            gh: Ok(fake_gh(d.path(), r#"echo '{"title":"Hello"}'"#)),
            owner: "o".into(),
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
}
