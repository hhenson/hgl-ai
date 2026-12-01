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
    let bus = Bus::connect(&cfg).await?;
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

/// An issue's title through `gh issue view` on [`GhCli`]: bounded by [`TITLE_TIMEOUT`],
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
            .block_on(branch_pr_head(gh, &self.owner, repo, branch, "open"))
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
    let slug = format!("{owner}/{repo}");
    let args = [
        "pr",
        "list",
        "--repo",
        &slug,
        "--head",
        branch,
        "--state",
        "open",
        "--limit",
        "100",
        "--json",
        "number,headRefName,headRefOid,headRepository,headRepositoryOwner,body",
    ];
    let out = exec::text(gh, args.map(String::from).to_vec())
        .await
        .map_err(|_| "PR lookup failed".to_string())?;
    let pulls: Vec<serde_json::Value> =
        serde_json::from_str(&out).map_err(|_| "invalid PR response".to_string())?;
    if pulls.len() >= 100 {
        return Err("too many matching PRs".into());
    }
    let mut found = None;
    for pr in pulls {
        let number = pr
            .get("number")
            .and_then(|v| v.as_u64())
            .ok_or("invalid PR response")?;
        let name = pr
            .get("headRefName")
            .and_then(|v| v.as_str())
            .ok_or("invalid PR response")?;
        let source_owner = pr
            .pointer("/headRepositoryOwner/login")
            .and_then(|v| v.as_str())
            .ok_or("invalid PR response")?;
        let source_repo = pr
            .pointer("/headRepository/name")
            .and_then(|v| v.as_str())
            .ok_or("invalid PR response")?;
        let head = pr
            .get("headRefOid")
            .and_then(|v| v.as_str())
            .ok_or("invalid PR response")?;
        if name == branch
            && source_owner.eq_ignore_ascii_case(owner)
            && source_repo.eq_ignore_ascii_case(repo)
            && (number == issue
                || body_names_task(
                    pr.get("body").and_then(|v| v.as_str()).unwrap_or(""),
                    owner,
                    repo,
                    issue,
                )
                || pr_closes_issue(gh, owner, repo, number, issue).await?)
        {
            hgl_ai_proto::check_head(head).map_err(|_| "invalid PR response")?;
            if found.is_some() {
                return Err("multiple matching PRs".into());
            }
            found = Some(head.to_string());
        }
    }
    Ok(found)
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
    let query = "query($owner:String!,$repo:String!,$number:Int!){repository(owner:$owner,name:$repo){pullRequest(number:$number){closingIssuesReferences(first:100){nodes{number repository{nameWithOwner}} pageInfo{hasNextPage}}}}}";
    let args = vec![
        "api".to_string(),
        "graphql".to_string(),
        "-f".to_string(),
        format!("query={query}"),
        "-f".to_string(),
        format!("owner={owner}"),
        "-f".to_string(),
        format!("repo={repo}"),
        "-F".to_string(),
        format!("number={number}"),
    ];
    let response = exec::text(gh, args)
        .await
        .map_err(|_| "PR issue lookup failed".to_string())?;
    let data: serde_json::Value =
        serde_json::from_str(&response).map_err(|_| "invalid PR response".to_string())?;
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
    Ok(branch_pr_head(gh, owner, repo, branch, "merged")
        .await?
        .is_some())
}

async fn branch_pr_head<G: Gh>(
    gh: &G,
    owner: &str,
    repo: &str,
    branch: &str,
    state: &str,
) -> std::result::Result<Option<String>, String> {
    let slug = format!("{owner}/{repo}");
    let args = [
        "pr",
        "list",
        "--repo",
        &slug,
        "--head",
        branch,
        "--state",
        state,
        "--limit",
        "100",
        "--json",
        "headRefName,headRefOid,headRepository,headRepositoryOwner",
    ];
    let out = exec::text(gh, args.map(String::from).to_vec())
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
        let name = pull
            .get("headRefName")
            .and_then(|v| v.as_str())
            .ok_or("invalid PR response")?;
        let source_owner = pull
            .pointer("/headRepositoryOwner/login")
            .and_then(|v| v.as_str())
            .ok_or("invalid PR response")?;
        let source_repo = pull
            .pointer("/headRepository/name")
            .and_then(|v| v.as_str())
            .ok_or("invalid PR response")?;
        let head = pull
            .get("headRefOid")
            .and_then(|v| v.as_str())
            .ok_or("invalid PR response")?;
        if name == branch
            && source_owner.eq_ignore_ascii_case(owner)
            && source_repo.eq_ignore_ascii_case(repo)
        {
            hgl_ai_proto::check_head(head).map_err(|_| "invalid PR response")?;
            if found.is_some() && state != "merged" {
                return Err("multiple matching PRs".into());
            }
            found = Some(head.to_string());
        }
    }
    Ok(found)
}

/// `gh issue view ISSUE --repo OWNER/REPO --json title`: the title, else why not.
pub async fn issue_title<G: Gh>(
    gh: &G,
    owner: &str,
    repo: &str,
    issue: u64,
) -> std::result::Result<String, String> {
    let n = issue.to_string();
    let slug = format!("{owner}/{repo}");
    let args = ["issue", "view", &n, "--repo", &slug, "--json", "title"];
    let out = exec::text(gh, args.map(String::from).to_vec())
        .await
        .map_err(|e| e.to_string())?;
    let v: serde_json::Value =
        serde_json::from_str(&out).map_err(|e| format!("`gh issue view {n}`: {e}"))?;
    v.get("title")
        .and_then(|t| t.as_str())
        .map(String::from)
        .ok_or_else(|| format!("`gh issue view {n}`: no title in {}", out.trim()))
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
            r#"echo '[{"headRefName":"codex/q328-old","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","headRepository":{"name":"r"},"headRepositoryOwner":{"login":"o"}}]'"#,
        );
        assert!(
            merged_branch(&gh, "o", "r", "codex/q328-old")
                .await
                .unwrap()
        );
        let args = std::fs::read_to_string(d.path().join("args")).unwrap();
        assert!(args.contains("--state\nmerged\n"));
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
            r#"echo '[{"headRefName":"codex/q328-old","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","headRepository":{"name":"r"},"headRepositoryOwner":{"login":"o"}},{"headRefName":"codex/q328-old","headRefOid":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","headRepository":{"name":"r"},"headRepositoryOwner":{"login":"o"}}]'"#,
        );
        assert!(
            merged_branch(&gh, "o", "r", "codex/q328-old")
                .await
                .unwrap()
        );
        assert!(
            branch_pr_head(&gh, "o", "r", "codex/q328-old", "open")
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
            r#"case "$1" in
          pr) echo '[{"number":41,"headRefName":"claude/spec-place-assignment","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","headRepository":{"name":"r"},"headRepositoryOwner":{"login":"o"},"body":"Part of #283."}]';;
          api) echo '{"data":{"repository":{"pullRequest":{"closingIssuesReferences":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}}}';;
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
            r#"case "$2" in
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
            r#"echo '[{"headRefName":"codex/q231-new","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","headRepository":{"name":"r"},"headRepositoryOwner":{"login":"foreign"}}]'"#,
        );
        assert_eq!(
            branch_pr_head(&gh, "o", "r", "codex/q231-new", "open")
                .await
                .unwrap(),
            None
        );
        let gh = fake_gh(
            d.path(),
            r#"echo '[{"headRefName":"codex/q231-new","headRefOid":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","headRepository":{"name":"r"},"headRepositoryOwner":{"login":"o"}}]'"#,
        );
        assert_eq!(
            branch_pr_head(&gh, "o", "r", "codex/q231-new", "open")
                .await
                .unwrap(),
            Some("a".repeat(40))
        );
        assert_eq!(
            branch_pr_head(&gh, "o", "r", "codex/q231-other", "open")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn the_title_from_gh_issue_view() {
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
                "issue", "view", "27", "--repo", "o/hgl-ai", "--json", "title"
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
        assert!(why.contains("gh issue view 1"), "{why}");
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
