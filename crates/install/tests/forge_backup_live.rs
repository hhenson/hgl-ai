//! FORGE-15 restore drill against real `forgejo`, `nats-server`, `sqlite3` and `git` bare mirrors:
//!
//! - Hourly database + hub store backup to a second host, and `doctor` failing when > 2h old.
//! - Host lost after second host has staged merge (`refs/landing/<pr>`) and before forge `main` moved.
//! - Host lost after `main` moved and before acknowledgement (`landed.log`).
//! - Pull request and receipt newer than both copies with its merge staged (orphan `recovered/<change>`).
//! - Landing, merged PR, and issue newer than the dump + numbering raised above lost items.
//! - GitHub release newer than the dump (`public` and release record reconciled).
//! - Nothing lands before the reconcile pass ends (`forge.reconcile.<repo>` fence).
//! - `cannot satisfy` numbering stops the pass without opening anything or lifting the fence.

#![cfg(feature = "integration-tests")]

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use hgl_ai_bus::Bus;
use hgl_ai_config::ForgeInstall;
use hgl_ai_forge::http::{Boxed, Method, Reply, Request, Transport};
use hgl_ai_install::doctor::{self, Level};
use hgl_ai_install::forge::api::{Client, Req};
use hgl_ai_install::forge::{backup, product_cmd, provision, reconcile, render, staging};
use hgl_ai_install::{Env, RealSystem, System, nats};
use hgl_ai_proto::routing::RoutingEvent;
use hgl_ai_proto::{
    Family, Kind, Note, ROUTING_PREFIX, ReceiptKind, ReviewReceipt, STREAM_NOTES, STREAM_ROUTING,
    Seat, TaskKey, TreeRecord, Verdict,
};

use hgl_ai_test_hub::{HubOptions, TestHub, on_path};

const FORGEJO_START_TIMEOUT: Duration = Duration::from_secs(90);
const FORGEJO_POLL_INTERVAL: Duration = Duration::from_millis(200);
const DIAGNOSTIC_TAIL_BYTES: usize = 4096;

struct Running {
    child: Child,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
}

impl Running {
    fn diagnostics(&mut self) -> String {
        let status = match self.child.try_wait() {
            Ok(Some(s)) => format!("exited ({s})"),
            Ok(None) => "still running".to_string(),
            Err(e) => format!("try_wait error: {e}"),
        };
        let stdout = read_tail(&self.stdout_path, DIAGNOSTIC_TAIL_BYTES);
        let stderr = read_tail(&self.stderr_path, DIAGNOSTIC_TAIL_BYTES);
        format!(
            "forgejo process: {status}\n--- forgejo stdout ---\n{stdout}\n--- forgejo stderr ---\n{stderr}"
        )
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_tail(path: &Path, max_bytes: usize) -> String {
    let Ok(bytes) = std::fs::read(path) else {
        return "<unavailable>".to_string();
    };
    let tail = if bytes.len() > max_bytes {
        &bytes[bytes.len() - max_bytes..]
    } else {
        &bytes[..]
    };
    let text = String::from_utf8_lossy(tail);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "<empty>".to_string()
    } else {
        trimmed.to_string()
    }
}

fn run_reconcile<'a>(
    sys: &'a dyn System,
    bus: &'a Bus,
    client: &'a Client,
    numbering: &'a dyn reconcile::NumberingProvider,
    cfg: &'a reconcile::ReconcileRepoConfig<'a>,
) -> std::pin::Pin<
    Box<
        dyn std::future::Future<
                Output = std::result::Result<reconcile::ReconcileReport, reconcile::ReconcileError>,
            > + 'a,
    >,
> {
    Box::pin(hgl_ai_install::forge::reconcile::reconcile_repo(
        sys, bus, client, numbering, cfg,
    ))
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Wrapped {
    base: String,
    inner: Arc<dyn Transport>,
    listing: String,
}

impl Transport for Wrapped {
    fn send<'a>(&'a self, request: Request<'a>) -> Boxed<'a, hgl_ai_forge::Result<Reply>> {
        if !request.url.starts_with(&self.base) {
            let body = self.listing.clone();
            return Box::pin(async move { Ok(Reply::new(200, body)) });
        }
        self.inner.send(request)
    }
}

fn wrapped(url: &str, listing: String) -> Client {
    let inner = Client::new(url).unwrap();
    let base = inner.base().to_string();
    let transport = Arc::new(Wrapped {
        base: base.clone(),
        inner: inner.transport().clone(),
        listing,
    });
    Client::with_transport(base, transport)
}

struct FenceAfterMarkPr {
    base: String,
    inner: Arc<dyn Transport>,
    bus: Arc<Bus>,
    repo: String,
}

impl Transport for FenceAfterMarkPr {
    fn send<'a>(&'a self, request: Request<'a>) -> Boxed<'a, hgl_ai_forge::Result<Reply>> {
        let is_merge = request.method == Method::Post
            && request
                .url
                .strip_prefix(&self.base)
                .is_some_and(|p| p.contains("/pulls/") && p.ends_with("/merge"));
        Box::pin(async move {
            let res = self.inner.send(request).await;
            if is_merge {
                let _ = staging::set_reconcile_fence(
                    &self.bus,
                    &self.repo,
                    "reconcile started while landing paused after mark_pr_landed",
                )
                .await;
            }
            res
        })
    }
}

fn fence_after_mark_pr(client: &Client, bus: Arc<Bus>, repo: &str) -> Client {
    let base = client.base().to_string();
    let transport = Arc::new(FenceAfterMarkPr {
        base: base.clone(),
        inner: client.transport().clone(),
        bus,
        repo: repo.to_string(),
    });
    Client::with_transport(base, transport)
}

fn git(dir: &Path, token: Option<&str>, args: &[&str]) -> String {
    let mut c = Command::new("git");
    if let Some(t) = token {
        c.args(["-c", &format!("http.extraHeader=Authorization: token {t}")]);
    }
    let out = c
        .args([
            "-c",
            "user.name=drill",
            "-c",
            "user.email=drill@users.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}{}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap().trim().to_string()
}

async fn probe_forgejo_version(client: &Client, token: &str) -> Result<(), String> {
    let reply = client
        .send(Req::get("/version", token))
        .await
        .map_err(|e| format!("transport error: {e}"))?;
    if !reply.ok() {
        let body_preview: String = reply.body.chars().take(200).collect();
        return Err(format!("HTTP {} ({body_preview})", reply.status));
    }
    let has_version = reply
        .json()
        .and_then(|v| v["version"].as_str().map(|s| !s.is_empty()))
        .unwrap_or(false);
    if !has_version {
        let body_preview: String = reply.body.chars().take(200).collect();
        return Err(format!(
            "HTTP {} missing JSON version field ({body_preview})",
            reply.status
        ));
    }
    Ok(())
}

async fn wait_for_forgejo_ready(
    guard: &mut Running,
    client: &Client,
    token: &str,
    timeout: Duration,
) {
    let start = Instant::now();
    let mut last_probe_err = None;
    loop {
        if let Some(status) = guard.child.try_wait().expect("check forgejo status") {
            let probe = last_probe_err.as_deref().unwrap_or("not probed");
            let diag = guard.diagnostics();
            panic!(
                "forgejo exited before becoming HTTP-ready ({status}; last probe: {probe})\n{diag}"
            );
        }
        match probe_forgejo_version(client, token).await {
            Ok(()) => return,
            Err(err) => last_probe_err = Some(err),
        }
        if let Some(status) = guard.child.try_wait().expect("check forgejo status") {
            let probe = last_probe_err.as_deref().unwrap_or("not probed");
            let diag = guard.diagnostics();
            panic!(
                "forgejo exited during HTTP readiness probe ({status}; last probe: {probe})\n{diag}"
            );
        }
        if start.elapsed() >= timeout {
            let probe = last_probe_err.as_deref().unwrap_or("none");
            let diag = guard.diagnostics();
            panic!(
                "forgejo did not become HTTP-ready within {}s (last probe: {probe})\n{diag}",
                timeout.as_secs()
            );
        }
        tokio::time::sleep(FORGEJO_POLL_INTERVAL).await;
    }
}

async fn start_forgejo(
    bin: &Path,
    data: &Path,
    log_dir: &Path,
    url: &str,
    token: &str,
    ini_path: &str,
) -> Running {
    std::fs::create_dir_all(log_dir).unwrap();
    let stdout_path = log_dir.join("forgejo-web.stdout");
    let stderr_path = log_dir.join("forgejo-web.stderr");
    let stdout = std::fs::File::create(&stdout_path).unwrap();
    let stderr = std::fs::File::create(&stderr_path).unwrap();
    let child = Command::new(bin)
        .args(["--config", ini_path, "--work-path"])
        .arg(data)
        .arg("web")
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .unwrap();
    let mut guard = Running {
        child,
        stdout_path,
        stderr_path,
    };
    let client = Client::new(url).unwrap();
    wait_for_forgejo_ready(&mut guard, &client, token, FORGEJO_START_TIMEOUT).await;
    guard
}

fn start_nats_hub(root: &Path, conf_path: &Path, store_dir: &Path) -> TestHub {
    std::fs::create_dir_all(store_dir).unwrap();
    let _ = std::fs::remove_file(nats::pid_path(store_dir));
    let conf = nats::render_conf("127.0.0.1", 0, store_dir, &nats::Auth::Token("drilltok"));
    HubOptions::conf(conf)
        .dir(root)
        .conf_path(conf_path)
        .start()
}

fn restart_nats_hub(hub: &mut TestHub, store_dir: &Path) {
    let _ = std::fs::remove_file(nats::pid_path(store_dir));
    hub.start_same_port();
}

async fn connect_bus(port: u16) -> Bus {
    let url = format!("nats://127.0.0.1:{port}");
    for _ in 0..50 {
        if let Ok(b) = Bus::connect_url(&url, Some("drilltok".into())).await {
            return b;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Bus::connect_url(&url, Some("drilltok".into()))
        .await
        .unwrap()
}

fn make_commit(work: &Path, branch: &str, file: &str, content: &str, msg: &str) -> String {
    git(work, None, &["checkout", "-B", branch]);
    std::fs::write(work.join(file), content).unwrap();
    git(work, None, &["add", file]);
    git(work, None, &["commit", "-m", msg]);
    git(work, None, &["rev-parse", "HEAD"])
}

fn make_merge(work: &Path, base_sha: &str, branch: &str, msg: &str) -> String {
    git(work, None, &["checkout", "--detach", base_sha]);
    git(work, None, &["merge", "--no-ff", "-m", msg, branch]);
    git(work, None, &["rev-parse", "HEAD"])
}

async fn open_pr(
    client: &Client,
    token: &str,
    owner: &str,
    repo: &str,
    title: &str,
    head: &str,
    base: &str,
) -> u64 {
    let body = serde_json::json!({
        "title": title,
        "head": head,
        "base": base,
    })
    .to_string();
    let r = client
        .send(Req::with(
            "POST",
            format!("/repos/{owner}/{repo}/pulls"),
            token,
            &body,
        ))
        .await
        .unwrap();
    assert_eq!(r.status, 201, "create pr {title}: {}", r.body);
    r.json().unwrap()["number"].as_u64().unwrap()
}

async fn get_pr(
    client: &Client,
    token: &str,
    owner: &str,
    repo: &str,
    pr: u64,
) -> serde_json::Value {
    let r = client
        .send(Req::get(format!("/repos/{owner}/{repo}/pulls/{pr}"), token))
        .await
        .unwrap();
    assert!(r.ok(), "GET PR #{pr}: {} {}", r.status, r.body);
    r.json().unwrap()
}

#[tokio::test]
async fn forge15_backup_reconcile_numbering_and_restore_drill() {
    let Some(forgejo_bin) = on_path("forgejo") else {
        eprintln!("skipped: no forgejo on PATH");
        return;
    };
    if on_path("sqlite3").is_none() || on_path("git").is_none() || on_path("tar").is_none() {
        eprintln!("skipped: missing sqlite3, git or tar");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let me = String::from_utf8(Command::new("whoami").output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_string();

    let forge_port = free_port();
    let data = root.join("forge-data");
    let hub_store = root.join("hub-store");
    let nats_conf = root.join("nats.conf");
    let second_host = root.join("second-host");
    let mirror_dir = second_host.join("repos/one.git");
    let off_host_dumps = second_host.join("dumps");
    let github_remote = root.join("github-remote/one.git");
    let work_root = root.join("reconcile-work");
    std::fs::create_dir_all(&off_host_dumps).unwrap();
    std::fs::create_dir_all(&work_root).unwrap();

    let stub = root.join("no-service-manager");
    std::fs::write(&stub, "#!/bin/sh\nprintf 'not-found\\n'\n").unwrap();
    std::fs::set_permissions(&stub, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    let f: ForgeInstall = toml::from_str(&format!(
        r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
url = "http://127.0.0.1:{forge_port}"
owner = "fleet"
repos = ["one"]
binary = "{bin}"
[server]
listen = "127.0.0.1:{forge_port}"
run_user = "{me}"
data_dir = "{data}"
download_base = "https://releases.invalid/download"
releases_url = "https://releases.invalid/api"
admin_token_file = "{data}/admin.token"
unit_dir = "{root}/units"
service_manager = "{stub}"
[[user]]
name = "lander"
role = "lander"
[[user]]
name = "bridge-a"
role = "bridge"
[[user]]
name = "builder-a"
role = "builder"
[backup]
mirror_url = "{second}/repos/{{repo}}.git"
off_host_dir = "{dumps}"
dump_dir = "{data}/backup"
hub_store_dir = "{hub}"
max_dump_age_secs = 7200
"#,
        bin = forgejo_bin.display(),
        data = data.display(),
        root = root.display(),
        stub = stub.display(),
        second = second_host.display(),
        dumps = off_host_dumps.display(),
        hub = hub_store.display(),
    ))
    .unwrap();
    f.validate().unwrap();
    let s = f.server.as_ref().unwrap();
    let b = f.backup.as_ref().unwrap();
    let sys = RealSystem::new(
        Env::with_profile(
            root.join("config.toml"),
            hgl_ai_config::install::InstallProfile::legacy().clone(),
        )
        .unwrap(),
    );

    for d in ["data", "repos", "tokens", "custom/conf", "log", "backup"] {
        std::fs::create_dir_all(data.join(d)).unwrap();
    }
    let secret = |kind: &str| {
        let out = sys
            .run(&product_cmd(&f, s, &["generate", "secret", kind]))
            .unwrap();
        assert!(out.ok(), "generate secret {kind}: {}", out.detail());
        out.stdout.trim().to_string()
    };
    let secrets = render::Secrets {
        secret_key: secret("SECRET_KEY"),
        internal_token: secret("INTERNAL_TOKEN"),
        jwt_secret: secret("JWT_SECRET"),
        lfs_jwt_secret: secret("LFS_JWT_SECRET"),
    };
    let ini = render::app_ini(&f, s, &secrets).unwrap();
    let ini_path = render::ini_path(s);
    std::fs::write(&ini_path, &ini).unwrap();
    assert!(sys.run(&product_cmd(&f, s, &["migrate"])).unwrap().ok());
    assert!(
        sys.run(&product_cmd(
            &f,
            s,
            &[
                "admin",
                "user",
                "create",
                "--admin",
                "--username",
                "fleet",
                "--email",
                "fleet@users.invalid",
                "--random-password",
                "--must-change-password=false",
            ],
        ))
        .unwrap()
        .ok()
    );
    let admin = sys
        .run(&product_cmd(
            &f,
            s,
            &[
                "admin",
                "user",
                "generate-access-token",
                "--username",
                "fleet",
                "--token-name",
                "admin",
                "--scopes",
                "all",
                "--raw",
            ],
        ))
        .unwrap()
        .stdout
        .trim()
        .to_string();
    std::fs::write(&s.admin_token_file, format!("{admin}\n")).unwrap();
    sys.chmod(Path::new(&s.admin_token_file), 0o600).unwrap();

    let mut nats_hub = start_nats_hub(root, &nats_conf, &hub_store);
    let nats_port = nats_hub.port();
    let bus = connect_bus(nats_port).await;
    bus.provision().await.unwrap();

    let mut forge_proc = start_forgejo(&forgejo_bin, &data, root, &f.url, &admin, &ini_path).await;
    let client = Client::new(&f.url).unwrap();

    // Create repository `one`, enable manual-merge, provision users & main protection.
    let made = client
        .send(Req::with(
            "POST",
            "/user/repos",
            &admin,
            r#"{"name":"one","auto_init":true,"default_branch":"main","private":true}"#,
        ))
        .await
        .unwrap_or_else(|e| panic!("POST /user/repos failed: {e}\n{}", forge_proc.diagnostics()));
    assert_eq!(
        made.status,
        201,
        "{}\n{}",
        made.body,
        forge_proc.diagnostics()
    );
    let patched = client
        .send(Req::with(
            "PATCH",
            "/repos/fleet/one",
            &admin,
            r#"{"allow_manual_merge":true}"#,
        ))
        .await
        .unwrap_or_else(|e| {
            panic!(
                "PATCH /repos/fleet/one failed: {e}\n{}",
                forge_proc.diagnostics()
            )
        });
    assert!(
        patched.ok(),
        "PATCH repo: {} {}\n{}",
        patched.status,
        patched.body,
        forge_proc.diagnostics()
    );
    provision::provision(&sys, &f, &client)
        .await
        .unwrap_or_else(|e| panic!("provision failed: {e}\n{}", forge_proc.diagnostics()));

    let lander_tok = read(&data.join("tokens/lander"));
    let bridge_tok = read(&data.join("tokens/bridge-a"));
    let forge_git_url = format!("http://127.0.0.1:{forge_port}/fleet/one.git");
    let mirror_url = b.mirror_url_for("fleet", "one");

    // Clone forge into a local worktree, set up bare second-host mirror and GitHub stand-in at C0.
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(root, Some(&lander_tok), &["clone", &forge_git_url, "work"]);
    let c0 = git(&work, None, &["rev-parse", "HEAD"]);
    std::fs::create_dir_all(&mirror_dir).unwrap();
    git(
        &mirror_dir,
        None,
        &["init", "--bare", "--initial-branch=main"],
    );
    git(&work, None, &["push", &mirror_url, "HEAD:refs/heads/main"]);
    std::fs::create_dir_all(&github_remote).unwrap();
    git(
        &github_remote,
        None,
        &["init", "--bare", "--initial-branch=main"],
    );
    git(
        &work,
        None,
        &[
            "push",
            &github_remote.display().to_string(),
            "HEAD:refs/heads/main",
        ],
    );
    git(
        &work,
        None,
        &["push", &mirror_url, &format!("{c0}:refs/heads/public")],
    );
    git(
        &work,
        Some(&lander_tok),
        &["push", &forge_git_url, &format!("{c0}:refs/heads/public")],
    );
    // Baseline in release-back.one.
    bus.build_put(
        "release-back.one",
        serde_json::to_vec(&serde_json::json!({
            "baseline": c0,
            "initial_public": c0,
        }))
        .unwrap()
        .as_slice(),
    )
    .await
    .unwrap();

    let version_r = client.send(Req::get("/version", &admin)).await.unwrap();
    let running_ver = version_r.json().unwrap()["version"]
        .as_str()
        .unwrap()
        .split('+')
        .next()
        .unwrap()
        .to_string();
    let http_doc = wrapped(&f.url, format!(r#"[{{"tag_name":"v{running_ver}"}}]"#));

    // ---- 1. Backup & doctor 2-hour age check + 0o600 permissions + off-host hub integrity ----
    let t0 = DateTime::parse_from_rfc3339("2026-12-03T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    backup::backup_at(&sys, &f, Some(&hub_store), t0).unwrap();
    let latest0: backup::LatestDump =
        serde_json::from_str(&read(&off_host_dumps.join("latest.json"))).unwrap();
    for p in [
        off_host_dumps.join("latest.json"),
        off_host_dumps.join(&latest0.forge_dump),
        off_host_dumps.join(latest0.hub_store.as_deref().unwrap()),
    ] {
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "off-host {} mode={mode:o}", p.display());
    }
    let ok_checks =
        doctor::forge_checks_at(&sys, &f, &http_doc, t0 + chrono::Duration::minutes(90)).await;
    let backup_ok = ok_checks.iter().find(|c| c.name == "forge backup").unwrap();
    assert_eq!(backup_ok.level, Level::Ok, "{backup_ok:?}");
    // Co-located hub check using `[server].store_dir` even without `[forge_install.backup].hub_store_dir`.
    let mut f_colocated = f.clone();
    f_colocated.backup.as_mut().unwrap().hub_store_dir = None;
    let colocated_ok = doctor::forge_checks_for_at(
        &sys,
        &f_colocated,
        &http_doc,
        Some(&hub_store),
        t0 + chrono::Duration::minutes(90),
    )
    .await;
    assert_eq!(
        colocated_ok
            .iter()
            .find(|c| c.name == "forge backup")
            .unwrap()
            .level,
        Level::Ok,
        "{colocated_ok:?}"
    );
    // Deleting off-host hub archive must fail `doctor` even though local copy still exists!
    let off_hub0 = off_host_dumps.join(latest0.hub_store.as_deref().unwrap());
    let saved_hub0 = std::fs::read(&off_hub0).unwrap();
    std::fs::remove_file(&off_hub0).unwrap();
    let missing_hub =
        doctor::forge_checks_at(&sys, &f, &http_doc, t0 + chrono::Duration::minutes(90)).await;
    let hub_c = missing_hub
        .iter()
        .find(|c| c.name == "forge backup")
        .unwrap();
    assert_eq!(hub_c.level, Level::Fail, "{hub_c:?}");
    let colocated_missing = doctor::forge_checks_for_at(
        &sys,
        &f_colocated,
        &http_doc,
        Some(&hub_store),
        t0 + chrono::Duration::minutes(90),
    )
    .await;
    assert_eq!(
        colocated_missing
            .iter()
            .find(|c| c.name == "forge backup")
            .unwrap()
            .level,
        Level::Fail,
        "{colocated_missing:?}"
    );
    std::fs::write(&off_hub0, saved_hub0).unwrap();
    std::fs::set_permissions(
        &off_hub0,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    let stale_checks =
        doctor::forge_checks_at(&sys, &f, &http_doc, t0 + chrono::Duration::minutes(121)).await;
    let backup_stale = stale_checks
        .iter()
        .find(|c| c.name == "forge backup")
        .unwrap();
    assert_eq!(backup_stale.level, Level::Fail, "{backup_stale:?}");

    // ---- 2. Host lost AFTER second host has staged merge and BEFORE forge main moved ----
    let _h1 = make_commit(&work, "feat-1", "f1.txt", "one\n", "feat 1");
    git(
        &work,
        Some(&bridge_tok),
        &["push", &forge_git_url, "feat-1"],
    );
    let pr1 = open_pr(
        &client,
        &bridge_tok,
        "fleet",
        "one",
        "feat 1",
        "feat-1",
        "main",
    )
    .await;
    assert_eq!(pr1, 1);

    let t1 = t0 + chrono::Duration::minutes(10);
    backup::backup_at(&sys, &f, Some(&hub_store), t1).unwrap();
    let latest1: backup::LatestDump =
        serde_json::from_str(&read(&off_host_dumps.join("latest.json"))).unwrap();

    let m1 = make_merge(&work, &c0, "feat-1", "Merge PR #1");
    // Stage to second host ONLY, then lose the host before forge's main moves!
    staging::push_staged_ref(&sys, &work, &mirror_url, &m1, &staging::pr_change_id(pr1)).unwrap();

    drop(forge_proc);
    nats_hub.stop();
    backup::restore_from_dump(
        &sys,
        &f,
        &off_host_dumps.join(&latest1.forge_dump),
        latest1
            .hub_store
            .as_deref()
            .map(|n| off_host_dumps.join(n))
            .as_deref(),
        Some(&hub_store),
    )
    .unwrap();
    assert!(
        backup::restore_marker_path(&data, "one").exists(),
        "restore_from_dump writes pre-reconcile restore marker"
    );
    restart_nats_hub(&mut nats_hub, &hub_store);
    let bus = connect_bus(nats_port).await;
    forge_proc = start_forgejo(&forgejo_bin, &data, root, &f.url, &admin, &ini_path).await;
    let client = Client::new(&f.url).unwrap();

    // A remote lander without access to `data_dir` (`data_dir: None`) hitting an unfenced hub
    // snapshot before first reconcile must STILL refuse via the shared Forgejo restore fence!
    let remote_refused = staging::stage_and_land(
        &sys,
        &bus,
        &client,
        &staging::StageTarget {
            repo: "one",
            owner: "fleet",
            pr: pr1,
            change: &staging::pr_change_id(pr1),
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: Some(&admin),
            mirror_url: &mirror_url,
            merge_sha: &m1,
            work_dir: &work,
            data_dir: None,
        },
        || async { Ok(()) },
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        remote_refused.contains("archived") || remote_refused.contains("reconcile"),
        "{remote_refused}"
    );

    // Nothing lands while the disk restore marker (or hub fence) is present!
    let refused = staging::stage_and_land(
        &sys,
        &bus,
        &client,
        &staging::StageTarget {
            repo: "one",
            owner: "fleet",
            pr: pr1,
            change: &staging::pr_change_id(pr1),
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: Some(&admin),
            mirror_url: &mirror_url,
            merge_sha: &m1,
            work_dir: &work,
            data_dir: Some(&data),
        },
        || async { Ok(()) },
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(refused.contains("reconcile"), "{refused}");
    staging::set_reconcile_fence(&bus, "one", "restored after crash before main")
        .await
        .unwrap();

    let numbering = reconcile::default_numbering(&sys, &f);
    let rep1 = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap();
    assert!(!backup::restore_marker_path(&data, "one").exists());
    assert_eq!(rep1.main_sha, c0);
    assert_eq!(rep1.kept_staged_refs, vec!["1"]);
    assert_eq!(
        get_pr(&client, &admin, "fleet", "one", pr1).await["state"],
        "open"
    );

    // Now PR #1 goes through landing cleanly and lands once.
    staging::stage_and_land(
        &sys,
        &bus,
        &client,
        &staging::StageTarget {
            repo: "one",
            owner: "fleet",
            pr: pr1,
            change: &staging::pr_change_id(pr1),
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: Some(&admin),
            mirror_url: &mirror_url,
            merge_sha: &m1,
            work_dir: &work,
            data_dir: Some(&data),
        },
        || async {
            bus.append_line("landed.log", &format!("20261203T101500Z one #{pr1} {m1}"))
                .await?;
            Ok(())
        },
    )
    .await
    .unwrap();
    assert!(
        staging::list_staged_refs(&sys, &work, &mirror_url)
            .unwrap()
            .is_empty()
    );

    // ---- 3. Host lost AFTER main moved and BEFORE acknowledgement ----
    let _h2 = make_commit(&work, "feat-2", "f2.txt", "two\n", "feat 2");
    git(
        &work,
        Some(&bridge_tok),
        &["push", &forge_git_url, "feat-2"],
    );
    let pr2 = open_pr(
        &client,
        &bridge_tok,
        "fleet",
        "one",
        "feat 2",
        "feat-2",
        "main",
    )
    .await;
    assert_eq!(pr2, 2);

    let t2 = t0 + chrono::Duration::minutes(20);
    backup::backup_at(&sys, &f, Some(&hub_store), t2).unwrap();
    let latest2: backup::LatestDump =
        serde_json::from_str(&read(&off_host_dumps.join("latest.json"))).unwrap();

    let m2 = make_merge(&work, &m1, "feat-2", "Merge PR #2");
    staging::push_staged_ref(&sys, &work, &mirror_url, &m2, &staging::pr_change_id(pr2)).unwrap();
    staging::push_forge_main(
        &sys,
        &work,
        &forge_git_url,
        Some(("lander", &lander_tok)),
        &m2,
        "main",
    )
    .unwrap();
    staging::push_mirror_main(&sys, &work, &mirror_url, &m2, "main").unwrap();
    // Host lost right before acknowledgement (`landed.log` not written, PR #2 still open in DB dump)!
    drop(forge_proc);
    nats_hub.stop();
    backup::restore_from_dump(
        &sys,
        &f,
        &off_host_dumps.join(&latest2.forge_dump),
        latest2
            .hub_store
            .as_deref()
            .map(|n| off_host_dumps.join(n))
            .as_deref(),
        Some(&hub_store),
    )
    .unwrap();
    restart_nats_hub(&mut nats_hub, &hub_store);
    let bus = Arc::new(connect_bus(nats_port).await);
    staging::set_reconcile_fence(&bus, "one", "restored after main moved before ack")
        .await
        .unwrap();
    forge_proc = start_forgejo(&forgejo_bin, &data, root, &f.url, &admin, &ini_path).await;
    let client = Client::new(&f.url).unwrap();

    let numbering = reconcile::default_numbering(&sys, &f);
    let rep2 = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(rep2.main_sha, m2);
    assert_eq!(rep2.closed_landed_prs, vec![pr2]);
    assert!(rep2.deleted_staged_refs.contains(&"2".to_string()));
    let pr2_after = get_pr(&client, &admin, "fleet", "one", pr2).await;
    assert_eq!(pr2_after["state"], "closed");
    assert_eq!(pr2_after["merged"], true);
    let landed_log = bus.state_get("landed.log").await.unwrap().unwrap().value;
    assert!(
        landed_log.contains(&format!("one #{pr2} {m2}")),
        "reconcile resumed landed.log: {landed_log}"
    );
    let pr2_landed_notes = bus
        .history(STREAM_NOTES, "hgl.notes.>", DateTime::UNIX_EPOCH, 100)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|m| serde_json::from_slice::<Note>(&m.payload).ok())
        .filter(|n| n.kind == Kind::Landed && n.repo.as_deref() == Some("one") && n.pr == Some(pr2))
        .count();
    assert_eq!(pr2_landed_notes, 1, "resumed landed note once");
    let merged_events = bus
        .history(
            hgl_ai_proto::STREAM_EVENTS,
            &hgl_ai_proto::EventKind::Merged.subject(),
            DateTime::UNIX_EPOCH,
            100,
        )
        .await
        .unwrap()
        .into_iter()
        .filter_map(|m| serde_json::from_slice::<hgl_ai_proto::Event>(&m.payload).ok())
        .filter(|event| event.pr == Some(pr2) && event.repo.as_deref() == Some("one"))
        .count();
    assert_eq!(
        merged_events, 1,
        "reconciliation publishes the merged event"
    );

    // ---- 3b. Paused landing fenced mid-flight + protected forge main reset + closed-merged recovery + closed recovered/<change> retire ----
    let _h2b = make_commit(&work, "feat-2b", "f2b.txt", "twob\n", "feat 2b paused");
    git(
        &work,
        Some(&bridge_tok),
        &["push", &forge_git_url, "feat-2b"],
    );
    let pr2b = open_pr(
        &client,
        &bridge_tok,
        "fleet",
        "one",
        "feat 2b",
        "feat-2b",
        "main",
    )
    .await;
    let m2b = make_merge(&work, &m2, "feat-2b", "Merge PR #2b");
    let fence_hook = fence_after_mark_pr(&client, bus.clone(), "one");
    let paused_err = staging::stage_and_land(
        &sys,
        &bus,
        &fence_hook,
        &staging::StageTarget {
            repo: "one",
            owner: "fleet",
            pr: pr2b,
            change: &staging::pr_change_id(pr2b),
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: Some(&admin),
            mirror_url: &mirror_url,
            merge_sha: &m2b,
            work_dir: &work,
            data_dir: Some(&data),
        },
        || async { Ok(()) },
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(paused_err.contains("reconcile"), "{paused_err}");
    // Mirror main must STILL be m2 while forge main moved to m2b and pr2b was marked merged!
    let mirror_refs = git(&work, None, &["ls-remote", &mirror_url, "refs/heads/main"]);
    assert!(mirror_refs.starts_with(&m2), "{mirror_refs}");

    // Reconcile resets protected forge main back to m2 without breaking branch protection AND
    // recovers closed-merged pr2b as `recovered/<pr2b>`.
    let rep2b = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(rep2b.main_sha, m2);
    let forge_refs = git(
        &work,
        Some(&lander_tok),
        &["ls-remote", &forge_git_url, "refs/heads/main"],
    );
    assert!(forge_refs.starts_with(&m2), "{forge_refs}");
    let prot_check = client
        .send(Req::get("/repos/fleet/one/branch_protections/main", &admin))
        .await
        .unwrap();
    assert_eq!(
        prot_check.status, 200,
        "main protection preserved after rollback"
    );
    let prot_json = prot_check.json().unwrap();
    assert_eq!(prot_json["enable_push"], true, "{prot_json}");
    assert_eq!(prot_json["enable_push_whitelist"], true, "{prot_json}");
    assert_eq!(
        prot_json["push_whitelist_usernames"],
        serde_json::json!(["lander"]),
        "{prot_json}"
    );
    assert_eq!(prot_json["enable_merge_whitelist"], true, "{prot_json}");
    assert_eq!(
        prot_json["merge_whitelist_usernames"],
        serde_json::json!(["lander"]),
        "{prot_json}"
    );
    assert_eq!(prot_json["apply_to_admins"], true, "{prot_json}");

    // Simulate an interrupted prior protection restoration (`forge.protection.one` saved while
    // `branch_protections/main` was deleted externally) followed by an early numbering stop:
    // the exact saved policy MUST be restored and verified BEFORE numbering checks run!
    bus.state_put("forge.protection.one", &prot_json.to_string())
        .await
        .unwrap();
    let del_prot = client
        .send(Req::with(
            "DELETE",
            "/repos/fleet/one/branch_protections/main",
            &admin,
            "",
        ))
        .await
        .unwrap();
    assert!(del_prot.ok(), "{}", del_prot.status);
    let cant_prot = reconcile::CannotSatisfyNumbering::new("stop after early protection restore");
    let prot_stopped = run_reconcile(
        &sys,
        &bus,
        &client,
        &cant_prot,
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(prot_stopped, reconcile::ReconcileError::Stopped { .. }),
        "{prot_stopped:?}"
    );
    let restored_early = client
        .send(Req::get("/repos/fleet/one/branch_protections/main", &admin))
        .await
        .unwrap();
    assert_eq!(restored_early.status, 200, "restored before early stop");
    assert_eq!(
        restored_early.json().unwrap()["apply_to_admins"],
        true,
        "restored early protection policy matched saved fields"
    );
    assert!(
        bus.state_get("forge.protection.one")
            .await
            .unwrap()
            .is_none()
    );
    let bridge_refused = Command::new("git")
        .args([
            "-c",
            &format!("http.extraHeader=Authorization: token {bridge_tok}"),
        ])
        .args(["push", &forge_git_url, &format!("{c0}:refs/heads/main")])
        .current_dir(&work)
        .output()
        .unwrap();
    assert!(
        !bridge_refused.status.success(),
        "bridge-a must still be rejected by restored protection"
    );
    staging::clear_reconcile_fence(&bus, "one").await.unwrap();
    assert_eq!(rep2b.recovered_prs.len(), 1, "{rep2b:?}");
    let rec2b_num = rep2b.recovered_prs[0].pr;
    // Close the recovered PR intentionally without merging -> next reconcile retires refs/landing/<pr2b>!
    let close_rec = client
        .send(Req::with(
            "PATCH",
            format!("/repos/fleet/one/pulls/{rec2b_num}"),
            &admin,
            r#"{"state":"closed"}"#,
        ))
        .await
        .unwrap();
    assert!(close_rec.ok(), "{}", close_rec.status);
    let rep2b_retire = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap();
    assert!(
        rep2b_retire
            .deleted_staged_refs
            .contains(&staging::pr_change_id(pr2b)),
        "{rep2b_retire:?}"
    );
    assert!(rep2b_retire.recovered_prs.is_empty(), "{rep2b_retire:?}");
    // Reset local `work` branch tip to m2 for subsequent commits.
    git(&work, None, &["checkout", "-B", "main", &m2]);

    // ---- 4. PR & receipt newer than BOTH copies with its merge staged (orphan recovery) ----
    let t3 = t0 + chrono::Duration::minutes(30);
    backup::backup_at(&sys, &f, Some(&hub_store), t3).unwrap();
    let latest3: backup::LatestDump =
        serde_json::from_str(&read(&off_host_dumps.join("latest.json"))).unwrap();

    let h3 = make_commit(&work, "feat-3", "f3.txt", "three\n", "feat 3 orphan");
    git(
        &work,
        Some(&bridge_tok),
        &["push", &forge_git_url, "feat-3"],
    );
    let pr3 = open_pr(
        &client,
        &bridge_tok,
        "fleet",
        "one",
        "feat 3",
        "feat-3",
        "main",
    )
    .await;
    assert!(pr3 > rec2b_num, "got pr3={pr3}");
    bus.state_put(
        "prs",
        &format!("one\t{pr3}\t{h3}\topen\tok\t0\tpass\t20261203T103100Z\n"),
    )
    .await
    .unwrap();
    let valid_receipt = ReviewReceipt {
        kind: ReceiptKind::Review,
        repo: "one".into(),
        pr: pr3,
        head: h3.clone(),
        main: m2.clone(),
        review_base: None,
        reviewer: Seat::new("reviewer-c").unwrap(),
        family: Family::Claude,
        model: "claude-opus-4-1".into(),
        verdict: Verdict::Clean,
        evidence: "reviewed feat-3 at h3 against m2".into(),
        limitations: String::new(),
        findings: vec![],
        disputes: BTreeMap::new(),
    };
    let mut pr3_receipt = Note::new(
        Seat::new("reviewer-c").unwrap(),
        Seat::new("controller").unwrap(),
        Kind::Receipt,
        serde_json::to_string(&valid_receipt).unwrap(),
    );
    pr3_receipt.repo = Some("one".into());
    pr3_receipt.issue = pr3;
    pr3_receipt.head = Some(h3.clone());
    bus.send(&pr3_receipt).await.unwrap();
    bus.verdict_put(
        &hgl_ai_proto::build::verdict_key("one", pr3, "linux", &h3, &m2, 1),
        "pass",
    )
    .await
    .unwrap();
    let m3 = make_merge(&work, &m2, "feat-3", "Merge PR #3");
    staging::push_staged_ref(&sys, &work, &mirror_url, &m3, &staging::pr_change_id(pr3)).unwrap();

    // Lose BOTH forge DB and hub store back to T3!
    drop(forge_proc);
    nats_hub.stop();
    backup::restore_from_dump(
        &sys,
        &f,
        &off_host_dumps.join(&latest3.forge_dump),
        latest3
            .hub_store
            .as_deref()
            .map(|n| off_host_dumps.join(n))
            .as_deref(),
        Some(&hub_store),
    )
    .unwrap();
    restart_nats_hub(&mut nats_hub, &hub_store);
    let bus = connect_bus(nats_port).await;
    staging::set_reconcile_fence(&bus, "one", "restored both stores before PR #3")
        .await
        .unwrap();
    forge_proc = start_forgejo(&forgejo_bin, &data, root, &f.url, &admin, &ini_path).await;
    let client = Client::new(&f.url).unwrap();

    let numbering = reconcile::default_numbering(&sys, &f);
    let rep3 = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(rep3.main_sha, m2, "orphan was not landed unreviewed");
    assert_eq!(rep3.recovered_prs.len(), 1, "{rep3:?}");
    let rec = &rep3.recovered_prs[0];
    assert_eq!(rec.branch, format!("recovered/{pr3}"));
    assert_eq!(rec.head, h3);
    assert!(rec.pr > pr3, "numbered above staged PR #{pr3}: {}", rec.pr);
    let rec_pr = get_pr(&client, &admin, "fleet", "one", rec.pr).await;
    assert_eq!(rec_pr["state"], "open");
    assert!(rec_pr["title"].as_str().unwrap().contains("[recovered]"));
    assert!(
        bus.verdict_keys(&hgl_ai_proto::build::verdict_prefix("one", rec.pr))
            .await
            .unwrap()
            .is_empty(),
        "recovered PR starts with no prior build verdicts and requires fresh gate review"
    );

    // PC-10 restart: re-running reconcile while recovered PR is still open must NOT open a second PR.
    let rep3_again = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(rep3_again.recovered_prs.len(), 1);
    assert_eq!(rep3_again.recovered_prs[0].pr, rec.pr);

    // 5926 P1 #1: advancing recovered/<change> PR's branch by 1 commit must stop reconcile and
    // preserve the later commit (never revert it with --force).
    git(&work, None, &["checkout", "-B", &rec.branch, &h3]);
    let h3_later = make_commit(
        &work,
        &rec.branch,
        "f3_later.txt",
        "later recovered work\n",
        "later commit on recovered",
    );
    git(
        &work,
        Some(&bridge_tok),
        &["push", &forge_git_url, &rec.branch],
    );
    let rec_conflict = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(rec_conflict, reconcile::ReconcileError::Stopped { .. }),
        "{rec_conflict:?}"
    );
    assert!(
        git(
            &work,
            Some(&lander_tok),
            &[
                "ls-remote",
                &forge_git_url,
                &format!("refs/heads/{}", rec.branch)
            ]
        )
        .starts_with(&h3_later),
        "reconcile must preserve later commit on recovered branch"
    );
    // Reset recovered branch to staged head and clear fence before landing with the EXACT m3 merge SHA!
    git(&work, None, &["checkout", "-B", &rec.branch, &h3]);
    git(
        &work,
        Some(&lander_tok),
        &[
            "push",
            "--force",
            &forge_git_url,
            &format!("{h3}:refs/heads/{}", rec.branch),
        ],
    );
    staging::clear_reconcile_fence(&bus, "one").await.unwrap();

    // Land the recovered PR cleanly using the IDENTICAL staged merge commit `m3`, then verify
    // `refs/landing/<pr3>` is retired on `rep4` with ONLY 1 `landed.log` entry and 1 `Kind::Landed` note!
    let m3_rec = m3.clone();
    staging::stage_and_land(
        &sys,
        &bus,
        &client,
        &staging::StageTarget {
            repo: "one",
            owner: "fleet",
            pr: rec.pr,
            change: &staging::pr_change_id(rec.pr),
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: Some(&admin),
            mirror_url: &mirror_url,
            merge_sha: &m3_rec,
            work_dir: &work,
            data_dir: Some(&data),
        },
        || async {
            bus.append_line(
                "landed.log",
                &format!("20261203T103500Z one #{} {m3_rec}", rec.pr),
            )
            .await?;
            Ok(())
        },
    )
    .await
    .unwrap();

    // ---- 5. Landing, merged PR, issue newer than dump + lost open PR branch + verdict/receipt floor + GitHub release ----
    let _h4b = make_commit(&work, "feat-4b", "f4b.txt", "four-b\n", "feat 4b");
    git(
        &work,
        Some(&bridge_tok),
        &["push", &forge_git_url, "feat-4b"],
    );
    let pr4b = open_pr(
        &client,
        &bridge_tok,
        "fleet",
        "one",
        "feat 4b",
        "feat-4b",
        "main",
    )
    .await;

    git(&work, None, &["checkout", "-B", "main", &m3_rec]);
    let h4c = make_commit(
        &work,
        "feat-4c",
        "f4c.txt",
        "four-c\n",
        "feat 4c lost branch",
    );
    git(
        &work,
        Some(&bridge_tok),
        &["push", &forge_git_url, "feat-4c"],
    );
    let pr4c = open_pr(
        &client,
        &bridge_tok,
        "fleet",
        "one",
        "feat 4c",
        "feat-4c",
        "main",
    )
    .await;

    // Exercise live backup while ordered cross-stream writes occur across STREAM_ROUTING,
    // STREAM_NOTES, and HGL_STATE; ensure at least tick 1 completes before snapshot begins.
    bus.state_put("pre-t4-anchor", "present").await.unwrap();
    let bus_conc = connect_bus(nats_port).await;
    async fn publish_cross_tick(bus_ref: &Bus, i: u64) {
        let ev_id = format!("conc-ev-{i}");
        let ev = RoutingEvent {
            id: ev_id.clone(),
            at: "20261203T104000Z".into(),
            task: TaskKey {
                repo: "conc".into(),
                issue: 9000 + i,
            },
            trigger: i,
            rule: "r1".into(),
            action: "route".into(),
            to: Some("w19".into()),
            reason: "cross-stream probe".into(),
            candidates: vec![],
            state: "ready".into(),
            by: "controller".into(),
            supersedes: None,
        };
        let mut n = Note::new(
            Seat::new("controller").unwrap(),
            Seat::new("w19").unwrap(),
            Kind::Note,
            format!("cross-note:{ev_id}"),
        );
        n.repo = Some("conc".into());
        n.issue = 9000 + i;
        bus_ref
            .publish_routing(
                &format!("{ROUTING_PREFIX}.conc.{}", 9000 + i),
                serde_json::to_vec(&ev).unwrap().as_slice(),
                &ev_id,
            )
            .await
            .unwrap();
        bus_ref.send(&n).await.unwrap();
        bus_ref
            .state_put("cross.order", &i.to_string())
            .await
            .unwrap();
    }
    publish_cross_tick(&bus_conc, 1).await;
    let writer = tokio::spawn(async move {
        for i in 2u64..=100 {
            publish_cross_tick(&bus_conc, i).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let t4 = t0 + chrono::Duration::minutes(40);
    let f_clone = f.clone();
    let hub_clone = hub_store.clone();
    let cfg_path = root.join("config.toml");
    tokio::task::spawn_blocking(move || {
        let sys_bg = RealSystem::new(
            Env::with_profile(
                cfg_path,
                hgl_ai_config::install::InstallProfile::legacy().clone(),
            )
            .unwrap(),
        );
        backup::backup_at(&sys_bg, &f_clone, Some(&hub_clone), t4).unwrap();
    })
    .await
    .unwrap();
    writer.await.unwrap();
    let latest4: backup::LatestDump =
        serde_json::from_str(&read(&off_host_dumps.join("latest.json"))).unwrap();

    // After T4: PR #4b (open in T4 dump) lands, PR #4c is staged on mirror (not landed), PR #5 opens & lands, issue opens, GitHub releases.
    let m4c = make_merge(&work, &m3_rec, "feat-4c", "Merge PR #4c staged");
    staging::push_staged_ref(&sys, &work, &mirror_url, &m4c, &staging::pr_change_id(pr4c)).unwrap();
    git(&work, None, &["checkout", "-B", "main", &m3_rec]);
    let m4b = make_merge(&work, &m3_rec, "feat-4b", "Merge PR #4b");
    staging::stage_and_land(
        &sys,
        &bus,
        &client,
        &staging::StageTarget {
            repo: "one",
            owner: "fleet",
            pr: pr4b,
            change: &staging::pr_change_id(pr4b),
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: Some(&admin),
            mirror_url: &mirror_url,
            merge_sha: &m4b,
            work_dir: &work,
            data_dir: Some(&data),
        },
        || async {
            bus.append_line("landed.log", &format!("20261203T104100Z one #{pr4b} {m4b}"))
                .await?;
            Ok(())
        },
    )
    .await
    .unwrap();

    let _h5 = make_commit(&work, "feat-5", "f5.txt", "five\n", "feat 5");
    git(
        &work,
        Some(&bridge_tok),
        &["push", &forge_git_url, "feat-5"],
    );
    let pr5 = open_pr(
        &client,
        &bridge_tok,
        "fleet",
        "one",
        "feat 5",
        "feat-5",
        "main",
    )
    .await;
    let m5 = make_merge(&work, &m4b, "feat-5", "Merge PR #5");
    staging::stage_and_land(
        &sys,
        &bus,
        &client,
        &staging::StageTarget {
            repo: "one",
            owner: "fleet",
            pr: pr5,
            change: &staging::pr_change_id(pr5),
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: Some(&admin),
            mirror_url: &mirror_url,
            merge_sha: &m5,
            work_dir: &work,
            data_dir: Some(&data),
        },
        || async {
            bus.append_line("landed.log", &format!("20261203T104200Z one #{pr5} {m5}"))
                .await?;
            Ok(())
        },
    )
    .await
    .unwrap();

    let issue6_r = client
        .send(Req::with(
            "POST",
            "/repos/fleet/one/issues",
            &bridge_tok,
            r#"{"title":"issue 6 after dump"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(issue6_r.status, 201);
    let issue6 = issue6_r.json().unwrap()["number"].as_u64().unwrap();
    assert_eq!(issue6, pr5 + 1);
    bus.state_put(
        "backlog",
        &format!("# read 20261203T104300Z\none\t{issue6}\tready\t20261203T104300Z\tissue 6\n"),
    )
    .await
    .unwrap();
    bus.tree_put(&TreeRecord {
        host: "linux192".into(),
        seat: Seat::new("w19").unwrap(),
        task: TaskKey {
            repo: "one".into(),
            issue: issue6,
        },
        review: false,
        path: root.join("tree-7").display().to_string(),
        branch: Some("codex/7-issue-6".into()),
        created_at: "20261203T104300Z".into(),
        size_bytes: 0,
        families: vec![Family::Gemini],
        class: None,
        class_seq: None,
        seq: Some(100),
        handoff_seq: Some(100),
        assign_seq: None,
        assign_done_seq: None,
        sequence_start: None,
    })
    .await
    .unwrap();

    // Durable hub floor records higher than DB/backlog/trees:
    // HGL_VERDICTS, STREAM_NOTES, HGL_ENDED, HGL_THREADS, STREAM_ROUTING, Batch, Train, HGL_BUILD.
    let verdict_only_pr = issue6 + 2;
    let receipt_only_issue = issue6 + 3;
    let ended_only_issue = issue6 + 4;
    let thread_only_issue = issue6 + 5;
    let routing_only_issue = issue6 + 6;
    let batch_draft_pr = issue6 + 7;
    let batch_omitted_pr = issue6 + 8;
    let batch_member_pr = issue6 + 9;
    let batch_dropped_pr = issue6 + 10;
    let train_car_pr = issue6 + 11;
    let build_only_issue = issue6 + 12;
    bus.verdict_put(
        &hgl_ai_proto::build::verdict_key("one", verdict_only_pr, "linux", &"1".repeat(40), &m5, 1),
        "pass",
    )
    .await
    .unwrap();
    let mut receipt = Note::new(
        Seat::new("builder-a").unwrap(),
        Seat::new("controller").unwrap(),
        Kind::Receipt,
        "build receipt after dump",
    );
    receipt.repo = Some("one".into());
    receipt.issue = receipt_only_issue;
    receipt.head = Some("2".repeat(40));
    bus.send(&receipt).await.unwrap();
    bus.ended_put(
        &Seat::new("w19").unwrap(),
        &TaskKey {
            repo: "one".into(),
            issue: ended_only_issue,
        },
        200,
    )
    .await
    .unwrap();
    bus.thread_put(
        "thread-floor-check",
        &serde_json::json!({
            "id": "thread-floor-check",
            "issue": format!("one#{thread_only_issue}"),
        }),
        0,
    )
    .await
    .unwrap();
    let floor_ev = RoutingEvent {
        id: "ev-floor-check".into(),
        at: "20261203T104400Z".into(),
        task: TaskKey {
            repo: "one".into(),
            issue: routing_only_issue,
        },
        trigger: 1,
        rule: "floor".into(),
        action: "route".into(),
        to: Some("w19".into()),
        reason: "numbering floor".into(),
        candidates: vec![],
        state: "ready".into(),
        by: "controller".into(),
        supersedes: None,
    };
    bus.publish_routing(
        &format!("{ROUTING_PREFIX}.one.{routing_only_issue}"),
        serde_json::to_vec(&floor_ev).unwrap().as_slice(),
        "ev-floor-check",
    )
    .await
    .unwrap();
    bus.state_put(
        "landing.one.batch-b1",
        &serde_json::json!({
            "id": "b1",
            "draft_pr": batch_draft_pr,
            "omitted": [batch_omitted_pr],
            "members": [{"pr": batch_member_pr, "head": &"3".repeat(40)}],
            "dropped": [{"pr": batch_dropped_pr, "head": &"4".repeat(40)}]
        })
        .to_string(),
    )
    .await
    .unwrap();
    bus.state_put(
        "landing.one.t",
        &serde_json::json!({
            "cars": [{"pr": train_car_pr}]
        })
        .to_string(),
    )
    .await
    .unwrap();
    bus.build_put(
        &format!("intake.one.{build_only_issue}"),
        serde_json::to_vec(&serde_json::json!({"forge_number": build_only_issue}))
            .unwrap()
            .as_slice(),
    )
    .await
    .unwrap();
    // 5926 P1 #3: native whitespace-separated `train.order.<repo>` and `authors.<repo>.<pr>` ledgers.
    let train_order_1 = 42040u64;
    let train_order_2 = 42041u64;
    let authors_pr = 42042u64;
    let authors_task = 42043u64;
    bus.state_put(
        "train.order.one",
        &format!("{train_order_1} {train_order_2}"),
    )
    .await
    .unwrap();
    bus.state_put(
        &format!("authors.one.{authors_pr}"),
        &format!("task {authors_task}\nfamily gpt w19 gpt-5.3\n"),
    )
    .await
    .unwrap();

    // GitHub release newer than the dump: full-history release commit G1 = merge [c0, m5] with Fork-Commit trailer.
    let g1 = make_merge(&work, &c0, &m5, &format!("Release 1\n\nFork-Commit: {m5}"));
    git(
        &work,
        None,
        &[
            "push",
            &github_remote.display().to_string(),
            &format!("{g1}:refs/heads/main"),
        ],
    );
    // Also wipe `release-back.one` to verify lost-record rebuild + public catch-up together!
    bus.build_del("release-back.one").await.unwrap();

    // Lose forge DB back to T4, AND delete `refs/heads/feat-4c` on Forgejo to simulate lost PR branch!
    drop(forge_proc);
    backup::restore_from_dump(
        &sys,
        &f,
        &off_host_dumps.join(&latest4.forge_dump),
        None,
        None,
    )
    .unwrap();
    git(
        &data.join("repos/fleet/one.git"),
        None,
        &["update-ref", "-d", "refs/heads/feat-4c"],
    );
    git(
        &data.join("repos/fleet/one.git"),
        None,
        &["update-ref", "-d", &format!("refs/pull/{pr4c}/head")],
    );
    staging::set_reconcile_fence(&bus, "one", "restored forge DB to T4")
        .await
        .unwrap();
    forge_proc = start_forgejo(&forgejo_bin, &data, root, &f.url, &admin, &ini_path).await;
    let client = Client::new(&f.url).unwrap();

    let numbering = reconcile::default_numbering(&sys, &f);
    // Missing `public_remote_url` while `public` exists must STOP reconcile with fence held!
    let missing_pub_err = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: None,
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(missing_pub_err, reconcile::ReconcileError::Stopped { ref reason, .. } if reason.contains("public_remote_url")),
        "{missing_pub_err:?}"
    );
    assert!(
        staging::reconcile_fence(&bus, "one")
            .await
            .unwrap()
            .is_some()
    );

    let rep4 = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap();

    assert_eq!(rep4.main_sha, m5);
    assert_eq!(rep4.public_sha.as_deref(), Some(g1.as_str()));
    let mirror_pub_after = git(
        &work,
        None,
        &["ls-remote", &mirror_url, "refs/heads/public"],
    );
    assert!(
        mirror_pub_after.starts_with(&g1),
        "mirror public must advance to g1 alongside forge/public: {mirror_pub_after}"
    );
    let forge_pub_after = git(
        &work,
        Some(&lander_tok),
        &["ls-remote", &forge_git_url, "refs/heads/public"],
    );
    assert!(forge_pub_after.starts_with(&g1), "{forge_pub_after}");
    assert!(rep4.closed_landed_prs.contains(&pr4b), "{rep4:?}");
    assert!(rep4.deleted_staged_refs.contains(&pr3.to_string()));
    let log_after_rec = bus.state_get("landed.log").await.unwrap().unwrap().value;
    assert!(
        log_after_rec.contains(&format!("one #{} {m3_rec}", rec.pr)),
        "recovered PR ack must remain in landed.log: {log_after_rec}"
    );
    assert!(
        !log_after_rec.contains(&format!("one #{pr3} {m3_rec}")),
        "retiring stale refs/landing/{pr3} must NOT append duplicate ack for stale PR: {log_after_rec}"
    );
    let exact_merge_landed_notes = bus
        .history(STREAM_NOTES, "hgl.notes.>", DateTime::UNIX_EPOCH, 200)
        .await
        .unwrap()
        .into_iter()
        .filter_map(|m| serde_json::from_slice::<Note>(&m.payload).ok())
        .filter(|n| {
            n.kind == Kind::Landed
                && n.repo.as_deref() == Some("one")
                && n.base.as_deref() == Some(m3_rec.as_str())
        })
        .count();
    assert_eq!(
        exact_merge_landed_notes, 1,
        "exact staged merge SHA must have only 1 Kind::Landed note (not both recovered and obsolete PR)"
    );
    assert!(
        rep4.kept_staged_refs.contains(&pr4c.to_string()),
        "{rep4:?}"
    );
    let reconstructed_4c = git(
        &work,
        Some(&lander_tok),
        &["ls-remote", &forge_git_url, "refs/heads/feat-4c"],
    );
    assert!(
        reconstructed_4c.starts_with(&h4c),
        "open PR branch reconstructed from M^2: {reconstructed_4c}"
    );
    git(
        &work,
        Some(&bridge_tok),
        &[
            "fetch",
            &forge_git_url,
            "+refs/heads/feat-4c:refs/remotes/reconstructed/feat-4c",
        ],
    );
    let pr4c_meta = get_pr(&client, &admin, "fleet", "one", pr4c).await;
    assert_eq!(pr4c_meta["state"], "open");
    assert_eq!(pr4c_meta["head"]["sha"].as_str(), Some(h4c.as_str()));
    assert_eq!(rep4.max_recorded_number, authors_task);
    let missing_nums: Vec<u64> = rep4.missing_from_db.iter().map(|m| m.number).collect();
    assert!(missing_nums.contains(&pr5), "{rep4:?}");
    assert!(missing_nums.contains(&issue6), "{rep4:?}");
    assert!(missing_nums.contains(&verdict_only_pr), "{rep4:?}");
    assert!(missing_nums.contains(&receipt_only_issue), "{rep4:?}");
    assert!(missing_nums.contains(&ended_only_issue), "{rep4:?}");
    assert!(missing_nums.contains(&thread_only_issue), "{rep4:?}");
    assert!(missing_nums.contains(&routing_only_issue), "{rep4:?}");
    assert!(missing_nums.contains(&batch_draft_pr), "{rep4:?}");
    assert!(missing_nums.contains(&batch_omitted_pr), "{rep4:?}");
    assert!(missing_nums.contains(&batch_member_pr), "{rep4:?}");
    assert!(missing_nums.contains(&batch_dropped_pr), "{rep4:?}");
    assert!(missing_nums.contains(&train_car_pr), "{rep4:?}");
    assert!(missing_nums.contains(&build_only_issue), "{rep4:?}");
    assert!(missing_nums.contains(&train_order_1), "{rep4:?}");
    assert!(missing_nums.contains(&train_order_2), "{rep4:?}");
    assert!(missing_nums.contains(&authors_pr), "{rep4:?}");
    assert!(missing_nums.contains(&authors_task), "{rep4:?}");

    // Verify replacement-host restoration of missing forge/public from mirror/public.
    git(
        &data.join("repos/fleet/one.git"),
        None,
        &["update-ref", "-d", "refs/heads/public"],
    );
    let empty_pub = root.join("empty-github.git");
    std::fs::create_dir_all(&empty_pub).unwrap();
    git(
        &empty_pub,
        None,
        &["init", "--bare", "--initial-branch=main"],
    );
    let missing_pub_mirror_only = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: None,
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(missing_pub_mirror_only, reconcile::ReconcileError::Stopped { ref reason, .. } if reason.contains("public_remote_url")),
        "{missing_pub_mirror_only:?}"
    );
    staging::clear_reconcile_fence(&bus, "one").await.unwrap();
    let rep_pub_restore = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&empty_pub.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(rep_pub_restore.public_sha.as_deref(), Some(g1.as_str()));
    assert!(
        git(
            &work,
            Some(&lander_tok),
            &["ls-remote", &forge_git_url, "refs/heads/public"]
        )
        .starts_with(&g1)
    );

    // Verify open PR source-ref conflict stops WITHOUT overwriting contributor's newer commit!
    git(&work, None, &["checkout", "-B", "feat-4c", &h4c]);
    let h4c_newer = make_commit(
        &work,
        "feat-4c",
        "f4c_extra.txt",
        "newer commit\n",
        "feat 4c contributor update",
    );
    git(
        &work,
        Some(&bridge_tok),
        &["push", &forge_git_url, "feat-4c"],
    );
    let conflict_err = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(conflict_err, reconcile::ReconcileError::Stopped { .. }),
        "{conflict_err:?}"
    );
    let still_newer = git(
        &work,
        Some(&lander_tok),
        &["ls-remote", &forge_git_url, "refs/heads/feat-4c"],
    );
    assert!(
        still_newer.starts_with(&h4c_newer),
        "reconcile must NEVER overwrite conflicting open PR branch: {still_newer}"
    );
    staging::delete_staged_ref(&sys, &work, &mirror_url, &pr4c.to_string()).unwrap();
    staging::clear_reconcile_fence(&bus, "one").await.unwrap();

    // Verify release-back.one was reconciled from GitHub's G1.
    let rb_entry = bus.build_get("release-back.one").await.unwrap().unwrap();
    let rb: serde_json::Value = serde_json::from_slice(&rb_entry.value).unwrap();
    assert_eq!(
        rb["confirmed"]["release_commit"].as_str(),
        Some(g1.as_str())
    );
    assert_eq!(rb["confirmed"]["fork_commit"].as_str(), Some(m5.as_str()));
    assert_eq!(rb["confirmed"]["history"].as_str(), Some("full"));

    // Verify next issue opened on Forgejo gets number > authors_task!
    let issue_next = client
        .send(Req::with(
            "POST",
            "/repos/fleet/one/issues",
            &bridge_tok,
            r#"{"title":"after restore"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(issue_next.status, 201);
    let next_num = issue_next.json().unwrap()["number"].as_u64().unwrap();
    assert!(
        next_num > authors_task,
        "next issue must be > {authors_task}, got {next_num}"
    );

    // ---- 5b. Off-host release cutover intent, old-trailer baseline, surviving second-host-lost,
    // operator archive preservation, and active un-PID-tracked hub backup refusal (5926 P1s) ----
    // 1) Pre-validation stops BEFORE moving `main` or `public` when cutover disagrees with GitHub main.
    git(&work, None, &["checkout", "-B", "main", &m5]);
    let b_trailer = make_commit(
        &work,
        "baseline-trailer",
        "baseline.txt",
        "cutover baseline carrying older Fork-Commit\n",
        &format!("Baseline cutover\n\nFork-Commit: {c0}"),
    );
    git(
        &work,
        Some(&lander_tok),
        &[
            "push",
            &forge_git_url,
            &format!("{b_trailer}:refs/heads/main"),
        ],
    );
    git(
        &work,
        None,
        &["push", &mirror_url, &format!("{b_trailer}:refs/heads/main")],
    );
    git(
        &work,
        None,
        &[
            "push",
            "--force",
            &mirror_url,
            &format!("{b_trailer}:refs/release/cutover/{g1}"),
        ],
    );
    git(
        &work,
        None,
        &[
            "push",
            "--force",
            &mirror_url,
            &format!("{g1}:refs/release/attempt-1"),
        ],
    );
    // Upstream main still points to `g1` (`!= b_trailer`), so reconcile MUST stop cleanly!
    let cutover_stop = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(cutover_stop, reconcile::ReconcileError::Stopped { .. }),
        "{cutover_stop:?}"
    );
    assert!(
        git(
            &work,
            Some(&lander_tok),
            &["ls-remote", &forge_git_url, "refs/heads/public"]
        )
        .starts_with(&g1),
        "failed cutover prevalidation must leave forge public at g1"
    );
    // Align GitHub main to `b_trailer`, but plant a conflicting `refs/release/closed` at `c0` (`!= g1`):
    // cutover reconcile MUST stop WITHOUT deleting the conflicting `closed` ref or changing `public`!
    git(
        &work,
        None,
        &[
            "push",
            "--force",
            &github_remote.display().to_string(),
            &format!("{b_trailer}:refs/heads/main"),
        ],
    );
    git(
        &work,
        Some(&lander_tok),
        &[
            "push",
            "--force",
            &forge_git_url,
            &format!("{c0}:refs/release/closed"),
        ],
    );
    staging::clear_reconcile_fence(&bus, "one").await.unwrap();
    let conflicting_closed_stop = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            conflicting_closed_stop,
            reconcile::ReconcileError::Stopped { .. }
        ),
        "{conflicting_closed_stop:?}"
    );
    assert!(
        git(
            &work,
            Some(&lander_tok),
            &["ls-remote", &forge_git_url, "refs/release/closed"]
        )
        .starts_with(&c0),
        "conflicting closed marker must be preserved when cutover stops"
    );
    assert!(
        git(
            &work,
            Some(&lander_tok),
            &["ls-remote", &forge_git_url, "refs/heads/public"]
        )
        .starts_with(&g1),
        "forge public must stay at g1 on conflicting closed stop"
    );
    git(
        &work,
        Some(&lander_tok),
        &["push", &forge_git_url, ":refs/release/closed"],
    );

    // Clear fence and run valid cutover: moves `public` G1 -> B, clears `confirmed`, deletes cutover ref,
    // ignores `refs/release/attempt-1`, and keeps old-trailer baseline as `baseline` (not `confirmed`)!
    staging::clear_reconcile_fence(&bus, "one").await.unwrap();
    let rep_cutover = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(rep_cutover.public_sha.as_deref(), Some(b_trailer.as_str()));
    assert!(
        git(
            &work,
            None,
            &["ls-remote", &mirror_url, "refs/heads/public"]
        )
        .starts_with(&b_trailer)
    );
    assert!(
        git(
            &work,
            None,
            &[
                "ls-remote",
                &mirror_url,
                &format!("refs/release/cutover/{g1}")
            ]
        )
        .is_empty()
    );
    assert!(
        git(
            &work,
            None,
            &["ls-remote", &mirror_url, "refs/release/attempt-1"]
        )
        .starts_with(&g1),
        "retained release attempt archive ref must stay untouched"
    );
    let rb_cutover: serde_json::Value = serde_json::from_slice(
        &bus.build_get("release-back.one")
            .await
            .unwrap()
            .unwrap()
            .value,
    )
    .unwrap();
    assert_eq!(rb_cutover["baseline"].as_str(), Some(b_trailer.as_str()));
    assert!(
        rb_cutover["confirmed"].is_null(),
        "old trailer baseline must not set confirmed: {rb_cutover}"
    );

    // 2a) PrimaryLost cutover restart where both `public` refs already reached `b_trailer`,
    // `release-back.one` still holds `pending(g1, b_trailer)`, and mirror still holds old `closed == g1`!
    let mut rb_mid: serde_json::Value = serde_json::from_slice(
        &bus.build_get("release-back.one")
            .await
            .unwrap()
            .unwrap()
            .value,
    )
    .unwrap();
    let rev_mid = bus
        .build_get("release-back.one")
        .await
        .unwrap()
        .unwrap()
        .revision;
    rb_mid["pending"] = serde_json::json!({ "from": g1, "to": b_trailer });
    bus.build_update(
        "release-back.one",
        &serde_json::to_vec(&rb_mid).unwrap(),
        rev_mid,
    )
    .await
    .unwrap();
    git(
        &work,
        None,
        &[
            "push",
            "--force",
            &mirror_url,
            &format!("{g1}:refs/release/closed"),
        ],
    );
    let rep_prim_mid = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(rep_prim_mid.public_sha.as_deref(), Some(b_trailer.as_str()));
    assert!(
        git(
            &work,
            None,
            &["ls-remote", &mirror_url, "refs/release/closed"]
        )
        .is_empty(),
        "stale matching closed=g1 ref must be retired during interrupted cutover restart"
    );
    let rb_after_mid: serde_json::Value = serde_json::from_slice(
        &bus.build_get("release-back.one")
            .await
            .unwrap()
            .unwrap()
            .value,
    )
    .unwrap();
    assert!(
        rb_after_mid.get("pending").is_none(),
        "pending must clear after retiring closed=g1: {rb_after_mid}"
    );

    // 2) Update 11 cutover restart boundary & SecondHostLost reseeding from hub `pending` + missing mirror!
    // Seed both `public` refs = b_trailer with `cutover/{g1}` still present on forge/mirror and `pending`
    // retained in `release-back.one`, then delete mirror `main`+`public`+`cutover` (`SecondHostLost`).
    let mut rb_pending: serde_json::Value = serde_json::from_slice(
        &bus.build_get("release-back.one")
            .await
            .unwrap()
            .unwrap()
            .value,
    )
    .unwrap();
    let rev_before_pend = bus
        .build_get("release-back.one")
        .await
        .unwrap()
        .unwrap()
        .revision;
    rb_pending["pending"] = serde_json::json!({ "from": g1, "to": b_trailer });
    bus.build_update(
        "release-back.one",
        &serde_json::to_vec(&rb_pending).unwrap(),
        rev_before_pend,
    )
    .await
    .unwrap();
    git(&mirror_dir, None, &["update-ref", "-d", "refs/heads/main"]);
    git(
        &mirror_dir,
        None,
        &["update-ref", "-d", "refs/heads/public"],
    );
    let rep_sec_lost = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::SecondHostLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(rep_sec_lost.main_sha, b_trailer);
    assert!(
        git(&work, None, &["ls-remote", &mirror_url, "refs/heads/main"]).starts_with(&b_trailer)
    );
    assert!(
        git(
            &work,
            None,
            &["ls-remote", &mirror_url, "refs/heads/public"]
        )
        .starts_with(&b_trailer)
    );
    let rb_after_pend: serde_json::Value = serde_json::from_slice(
        &bus.build_get("release-back.one")
            .await
            .unwrap()
            .unwrap()
            .value,
    )
    .unwrap();
    assert!(
        rb_after_pend.get("pending").is_none(),
        "pending must be cleared only after markers are gone: {rb_after_pend}"
    );

    // 2b) Active GitHub provider preserves open step-3 baseline awaiting step 4 when tips agree at B.
    let rep_gh_open_base = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::GitHub,
            controller_seat: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        rep_gh_open_base.public_sha.as_deref(),
        Some(b_trailer.as_str())
    );
    let rb_gh_open: serde_json::Value = serde_json::from_slice(
        &bus.build_get("release-back.one")
            .await
            .unwrap()
            .unwrap()
            .value,
    )
    .unwrap();
    assert!(
        rb_gh_open["closed_at"].is_null() && rb_gh_open.get("closed_from").is_none(),
        "open step-3 baseline must survive until step 4 under GitHub provider: {rb_gh_open}"
    );

    // 2c) Under Forge provider with no markers, arbitrary upstream descendant in fork main must STOP!
    git(&work, None, &["checkout", "-B", "main", &b_trailer]);
    let b_extra = make_commit(
        &work,
        "extra-descendant",
        "extra.txt",
        "extra in fork main\n",
        "extra baseline commit",
    );
    git(
        &work,
        Some(&lander_tok),
        &[
            "push",
            &forge_git_url,
            &format!("{b_extra}:refs/heads/main"),
        ],
    );
    git(
        &work,
        None,
        &["push", &mirror_url, &format!("{b_extra}:refs/heads/main")],
    );
    git(
        &work,
        None,
        &[
            "push",
            &github_remote.display().to_string(),
            &format!("{b_extra}:refs/heads/main"),
        ],
    );
    let desc_stop = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(desc_stop, reconcile::ReconcileError::Stopped { .. }),
        "{desc_stop:?}"
    );
    assert!(
        git(
            &work,
            Some(&lander_tok),
            &["ls-remote", &forge_git_url, "refs/heads/public"]
        )
        .starts_with(&b_trailer),
        "no-marker Forge check must not advance public to arbitrary descendant"
    );
    // Restore github_remote main to `b_trailer` and clear fence.
    git(
        &work,
        None,
        &[
            "push",
            "--force",
            &github_remote.display().to_string(),
            &format!("{b_trailer}:refs/heads/main"),
        ],
    );
    staging::clear_reconcile_fence(&bus, "one").await.unwrap();

    // 3) Interrupted restore-archive authorization consumed once: operator archive applied after a
    // numbering stop must NOT be cleared on retry!
    let marker_file = backup::restore_marker_path(&data, "one");
    std::fs::write(&marker_file, br#"{"archived_by_restore":true}"#).unwrap();
    client
        .send(Req::with(
            "PATCH",
            "/repos/fleet/one",
            &admin,
            r#"{"archived":true}"#,
        ))
        .await
        .unwrap();
    let cant_arch = reconcile::CannotSatisfyNumbering::new("stop with operator archive intact");
    let _ = run_reconcile(
        &sys,
        &bus,
        &client,
        &cant_arch,
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(
        client
            .send(Req::get("/repos/fleet/one", &admin))
            .await
            .unwrap()
            .json()
            .unwrap()["archived"],
        false,
        "first reconcile pass must unarchive restore-owned archive"
    );
    assert!(
        !backup::restore_marker_archived_by_restore(&sys, &data, "one").unwrap(),
        "restore archive authorization must be consumed durably on pass 1"
    );

    // Operator now archives repo independently before retry!
    let arch_set = client
        .send(Req::with(
            "PATCH",
            "/repos/fleet/one",
            &admin,
            r#"{"archived":true}"#,
        ))
        .await
        .unwrap();
    assert_eq!(arch_set.json().unwrap()["archived"], true);
    let _ = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        client
            .send(Req::get("/repos/fleet/one", &admin))
            .await
            .unwrap()
            .json()
            .unwrap()["archived"],
        true,
        "reconcile retry must preserve operator's independent archive after pass-1 unarchive"
    );

    // Seed `"attempted"` hub state while repo is archived (crash between unarchive mutation & hub delete +
    // subsequent operator archive): reconcile MUST stop cleanly and preserve `archived == true`!
    bus.state_put(&staging::restore_archive_key("one"), "attempted")
        .await
        .unwrap();
    let ambig_stop = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(ambig_stop, reconcile::ReconcileError::Stopped { .. }),
        "ambiguous attempted unarchive while archived must stop cleanly: {ambig_stop:?}"
    );
    assert_eq!(
        client
            .send(Req::get("/repos/fleet/one", &admin))
            .await
            .unwrap()
            .json()
            .unwrap()["archived"],
        true,
        "ambiguous attempted unarchive stop must preserve archived == true"
    );

    client
        .send(Req::with(
            "PATCH",
            "/repos/fleet/one",
            &admin,
            r#"{"archived":false}"#,
        ))
        .await
        .unwrap();
    // Once unarchived manually, retry consumes stale `"attempted"` marker cleanly and completes!
    run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap();
    assert!(
        bus.state_get(&staging::restore_archive_key("one"))
            .await
            .unwrap()
            .is_none(),
        "successful post-unarchive pass must consume attempted state key"
    );
    let _ = std::fs::remove_file(&marker_file);
    staging::clear_reconcile_fence(&bus, "one").await.unwrap();

    // 3b) Unrelated closed PR (different base/head) must NOT retire a staged ref.
    git(&work, None, &["checkout", "-B", "other-base", &b_extra]);
    git(
        &work,
        Some(&lander_tok),
        &[
            "push",
            &forge_git_url,
            &format!("{b_extra}:refs/heads/other-base"),
        ],
    );
    git(
        &work,
        None,
        &["checkout", "-B", "recovered/99901", &b_extra],
    );
    let old_unrelated = make_commit(
        &work,
        "recovered/99901",
        "unrelated.txt",
        "closed wrong-base commit\n",
        "unrelated closed pr commit",
    );
    git(
        &work,
        Some(&bridge_tok),
        &[
            "push",
            &forge_git_url,
            &format!("{old_unrelated}:refs/heads/recovered/99901"),
        ],
    );
    let wrong_base_pr = client
        .send(Req::with(
            "POST",
            "/repos/fleet/one/pulls",
            &bridge_tok,
            &serde_json::json!({
                "title": "Unrelated wrong-base PR",
                "head": "recovered/99901",
                "base": "other-base",
            })
            .to_string(),
        ))
        .await
        .unwrap()
        .json()
        .unwrap()["number"]
        .as_u64()
        .unwrap();
    client
        .send(Req::with(
            "PATCH",
            format!("/repos/fleet/one/pulls/{wrong_base_pr}"),
            &admin,
            r#"{"state":"closed"}"#,
        ))
        .await
        .unwrap();
    git(
        &work,
        Some(&admin),
        &["push", &forge_git_url, ":refs/heads/recovered/99901"],
    );
    git(&work, None, &["checkout", "-B", "staged-99901", &b_extra]);
    let head_99901 = make_commit(
        &work,
        "staged-99901",
        "s99901.txt",
        "staged 99901\n",
        "staged 99901 commit",
    );
    let staged_99901 = make_merge(&work, &b_extra, &head_99901, "Staged 99901");
    git(
        &work,
        None,
        &[
            "push",
            &mirror_url,
            &format!("{staged_99901}:refs/landing/99901"),
        ],
    );
    let rep_99901 = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap();
    assert!(
        !rep_99901.deleted_staged_refs.contains(&"99901".to_string()),
        "unrelated closed PR must not retire staged ref 99901: {rep_99901:?}"
    );
    assert!(
        git(
            &work,
            None,
            &["ls-remote", &mirror_url, "refs/landing/99901"]
        )
        .starts_with(&staged_99901),
        "staged ref 99901 must stay intact and be recovered"
    );
    assert!(
        git(
            &work,
            Some(&lander_tok),
            &["ls-remote", &forge_git_url, "refs/heads/recovered/99901"]
        )
        .starts_with(&head_99901),
        "expected-absent branch creation must succeed cleanly once"
    );
    // Clean up test PR/branch/staged ref 99901.
    for pr in &rep_99901.recovered_prs {
        if pr.branch == "recovered/99901" {
            client
                .send(Req::with(
                    "PATCH",
                    format!("/repos/fleet/one/pulls/{}", pr.pr),
                    &admin,
                    r#"{"state":"closed"}"#,
                ))
                .await
                .unwrap();
        }
    }
    git(&work, None, &["push", &mirror_url, ":refs/landing/99901"]);
    git(
        &work,
        Some(&admin),
        &["push", &forge_git_url, ":refs/heads/recovered/99901"],
    );
    git(
        &work,
        Some(&admin),
        &["push", &forge_git_url, ":refs/heads/other-base"],
    );

    // 4) Isolated live `nats-server` with PID file outside `store_dir`: `backup_at` must REFUSE
    // rather than publishing an unquiesced manifest!
    let iso_store = root.join("isolated-hub-store");
    let iso_conf = root.join("isolated-nats.conf");
    let iso_ports = root.join("isolated-nats-ports");
    std::fs::create_dir_all(&iso_store).unwrap();
    let mut iso_conf_txt =
        nats::render_conf("127.0.0.1", 0, &iso_store, &nats::Auth::Token("drilltok"));
    let other_pid_path = root.join("isolated-outside.pid");
    iso_conf_txt = iso_conf_txt.replace(
        &nats::pid_path(&iso_store).display().to_string(),
        &other_pid_path.display().to_string(),
    );
    let iso_guard = HubOptions::conf(iso_conf_txt)
        .dir(root)
        .ports_dir(&iso_ports)
        .conf_path(&iso_conf)
        .start();
    let iso_bus = connect_bus(iso_guard.port()).await;
    iso_bus.provision().await.unwrap();
    iso_bus.state_put("active", "1").await.unwrap();
    assert!(!nats::pid_path(&iso_store).exists());
    let unquiesced_err = backup::backup_at(
        &sys,
        &f,
        Some(&iso_store),
        t0 + chrono::Duration::minutes(45),
    )
    .unwrap_err()
    .to_string();
    assert!(
        unquiesced_err.contains("unquiesced") || unquiesced_err.contains("active hub store"),
        "{unquiesced_err}"
    );
    drop(iso_guard);

    // 4b) Stale/recycled non-`nats-server` PID in `nats.pid` must be refused BEFORE `SIGSTOP`!
    let recycled_store = root.join("recycled-pid-store");
    std::fs::create_dir_all(&recycled_store).unwrap();
    let mut decoy = Command::new("sleep").arg("10").spawn().unwrap();
    let decoy_pid = decoy.id().to_string();
    std::fs::write(nats::pid_path(&recycled_store), format!("{decoy_pid}\n")).unwrap();
    let recycled_err = backup::backup_at(
        &sys,
        &f,
        Some(&recycled_store),
        t0 + chrono::Duration::minutes(46),
    )
    .unwrap_err()
    .to_string();
    assert!(
        recycled_err.contains("not nats-server") || recycled_err.contains("recycled PID"),
        "{recycled_err}"
    );
    let decoy_stat = Command::new("ps")
        .args(["-o", "stat=", "-p", &decoy_pid])
        .output()
        .unwrap();
    let decoy_stat_str = String::from_utf8_lossy(&decoy_stat.stdout)
        .trim()
        .to_string();
    assert!(
        !decoy_stat_str.starts_with('T'),
        "recycled decoy PID must never be SIGSTOPped: stat={decoy_stat_str}"
    );
    let _ = decoy.kill();
    let _ = decoy.wait();

    // ---- 6. `cannot satisfy` stops the pass and keeps the fence ----
    staging::set_reconcile_fence(&bus, "one", "recheck cannot satisfy")
        .await
        .unwrap();
    let cant = reconcile::CannotSatisfyNumbering::new("provider cannot raise counter");
    let stopped = run_reconcile(
        &sys,
        &bus,
        &client,
        &cant,
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(stopped, reconcile::ReconcileError::Stopped { ref reason, .. } if reason.contains("cannot satisfy")),
        "{stopped:?}"
    );
    assert!(
        staging::reconcile_fence(&bus, "one")
            .await
            .unwrap()
            .is_some()
    );
    assert!(staging::assert_reconciled(&bus, "one").await.is_err());

    // ---- 7. Missing acknowledged landing commit in Git stops reconcile ----
    let missing_sha = "f".repeat(40);
    bus.append_line(
        "landed.log",
        &format!("20261203T105000Z one #999 {missing_sha}"),
    )
    .await
    .unwrap();
    let stopped_missing = run_reconcile(
        &sys,
        &bus,
        &client,
        numbering.as_ref(),
        &reconcile::ReconcileRepoConfig {
            repo: "one",
            owner: "fleet",
            main_branch: "main",
            forge_git_url: &forge_git_url,
            lander_user: "lander",
            lander_token: &lander_tok,
            admin_token: &admin,
            mirror_url: &mirror_url,
            public_remote_url: Some(&github_remote.display().to_string()),
            work_root: &work_root,
            data_dir: Some(&data),
            survivor: reconcile::SurvivingHost::PrimaryLost,
            release_provider: reconcile::ReleaseProvider::Forge,
            controller_seat: None,
        },
    )
    .await
    .unwrap_err();
    assert!(
        matches!(stopped_missing, reconcile::ReconcileError::Stopped { ref reason, .. } if reason.contains("missing from one main")),
        "{stopped_missing:?}"
    );
    assert!(
        staging::reconcile_fence(&bus, "one")
            .await
            .unwrap()
            .is_some()
    );

    // ---- 8. Verify restored hub store from concurrent T4 backup is readable in NATS ----
    drop(forge_proc);
    nats_hub.stop();
    backup::restore_from_dump(
        &sys,
        &f,
        &off_host_dumps.join(&latest4.forge_dump),
        latest4
            .hub_store
            .as_deref()
            .map(|n| off_host_dumps.join(n))
            .as_deref(),
        Some(&hub_store),
    )
    .unwrap();
    restart_nats_hub(&mut nats_hub, &hub_store);
    let restored_bus = connect_bus(nats_port).await;
    assert_eq!(
        restored_bus
            .state_get("pre-t4-anchor")
            .await
            .unwrap()
            .map(|e| e.value)
            .as_deref(),
        Some("present")
    );
    let ord_entry = restored_bus
        .state_get("cross.order")
        .await
        .unwrap()
        .expect("cross.order checkpoint must exist after live concurrent snapshot");
    {
        let ord: u64 = ord_entry.value.parse().unwrap();
        assert!(ord >= 1, "{ord}");
        let routing_msgs = restored_bus
            .history(
                STREAM_ROUTING,
                &format!("{ROUTING_PREFIX}.conc.>"),
                DateTime::UNIX_EPOCH,
                200,
            )
            .await
            .unwrap();
        let routing_ids: std::collections::BTreeSet<String> = routing_msgs
            .iter()
            .filter_map(|m| serde_json::from_slice::<RoutingEvent>(&m.payload).ok())
            .map(|e| e.id)
            .collect();
        let note_msgs = restored_bus
            .history(STREAM_NOTES, "hgl.notes.>", DateTime::UNIX_EPOCH, 200)
            .await
            .unwrap();
        let note_ids: std::collections::BTreeSet<String> = note_msgs
            .iter()
            .filter_map(|m| serde_json::from_slice::<Note>(&m.payload).ok())
            .filter_map(|n| {
                n.body
                    .strip_prefix("cross-note:")
                    .map(|s| s.trim().to_string())
            })
            .collect();
        for j in 1..=ord {
            let expected = format!("conc-ev-{j}");
            assert!(
                routing_ids.contains(&expected),
                "cross-stream invariant broken: order={ord} missing routing {expected}; routing={routing_ids:?} notes={note_ids:?}"
            );
            assert!(
                note_ids.contains(&expected),
                "cross-stream invariant broken: order={ord} missing note {expected}; routing={routing_ids:?} notes={note_ids:?}"
            );
        }
        for nid in &note_ids {
            assert!(
                routing_ids.contains(nid),
                "cross-stream invariant broken: note {nid} without routing"
            );
        }
    }
    restored_bus
        .state_put("post-restore-write", "ok")
        .await
        .unwrap();

    nats_hub.stop();

    // Verify independent quiesce watchdog resumes a SIGSTOPped target if the backup process is SIGKILLed,
    // AND verify `backup_service()` `ExecStopPost` + durable `dump_dir/hub-quiesce.state` retry recovery
    // recover a real suspended `nats-server` even when BOTH backup and watchdog are killed (unit stop).
    restart_nats_hub(&mut nats_hub, &hub_store);
    let nats_proc2 = nats_hub;
    let nats_pid2: u32 = std::fs::read_to_string(nats::pid_path(&hub_store))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(
        Command::new("kill")
            .args(["-STOP", &nats_pid2.to_string()])
            .status()
            .unwrap()
            .success()
    );
    // Simulate mid-backup `systemctl kill --kill-who=all` leaving durable state outside `.staging`:
    let svc_text =
        backup::backup_service(&root.join("bin/hgl-ai"), &root.join("config.toml"), &f, s);
    assert!(svc_text.contains("KillMode=process"), "{svc_text}");
    let exec_stop_cmd = svc_text
        .lines()
        .find_map(|l| l.strip_prefix("ExecStopPost=-/bin/sh -c "))
        .expect("backup_service must render ExecStopPost")
        .trim();
    // Unquote systemd word (`"..."` or `'...'`):
    let unquoted_cmd = if exec_stop_cmd.starts_with('"') && exec_stop_cmd.ends_with('"') {
        exec_stop_cmd[1..exec_stop_cmd.len() - 1]
            .replace("\\\"", "\"")
            .replace("\\\\", "\\")
    } else {
        exec_stop_cmd.to_string()
    };
    std::fs::write(
        b.dump_dir_for(s).join("hub-quiesce.state"),
        format!("{nats_pid2}\n"),
    )
    .unwrap();
    let lock = sys
        .lock_exclusive(&b.dump_dir_for(s).join("backup.lock"))
        .unwrap();
    let deferred = Command::new("/bin/sh")
        .args(["-c", &unquoted_cmd])
        .status()
        .unwrap();
    assert!(deferred.success(), "{deferred}");
    assert!(b.dump_dir_for(s).join("hub-quiesce.state").exists());
    drop(lock);

    let stop_status = Command::new("/bin/sh")
        .args(["-c", &unquoted_cmd])
        .status()
        .unwrap();
    assert!(stop_status.success(), "{stop_status}");
    assert!(!b.dump_dir_for(s).join("hub-quiesce.state").exists());
    let resumed_bus2 = connect_bus(nats_port).await;
    resumed_bus2
        .state_put("post-execstop-resume", "ok")
        .await
        .unwrap();

    // Also verify retry `backup_at` consumes durable `dump_dir/hub-quiesce.state` BEFORE removing `.staging`!
    assert!(
        Command::new("kill")
            .args(["-STOP", &nats_pid2.to_string()])
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(
        b.dump_dir_for(s).join("hub-quiesce.state"),
        format!("{nats_pid2}\n"),
    )
    .unwrap();
    backup::backup_at(
        &sys,
        &f,
        Some(&hub_store),
        t0 + chrono::Duration::minutes(50),
    )
    .unwrap();
    resumed_bus2
        .state_put("post-retry-recover", "ok")
        .await
        .unwrap();
    drop(nats_proc2);

    let watchdog_td = tempfile::tempdir().unwrap();
    let watchdog_staging = watchdog_td.path().join("watchdog-staging");
    std::fs::create_dir_all(&watchdog_staging).unwrap();
    let mut target = std::process::Command::new("sleep")
        .arg("10")
        .spawn()
        .unwrap();
    let mut standin = std::process::Command::new("sleep")
        .arg("10")
        .spawn()
        .unwrap();
    let target_pid = target.id().to_string();
    let standin_pid = standin.id().to_string();
    assert!(
        std::process::Command::new("kill")
            .args(["-STOP", &target_pid])
            .status()
            .unwrap()
            .success()
    );
    let (watchdog, tripped_file) = hgl_ai_install::forge::backup::spawn_quiesce_watchdog_for(
        &watchdog_staging,
        standin.id(),
        target.id(),
    )
    .unwrap()
    .unwrap();
    assert!(
        std::process::Command::new("kill")
            .args(["-KILL", &standin_pid])
            .status()
            .unwrap()
            .success()
    );
    let _ = standin.wait();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut resumed = false;
    while std::time::Instant::now() < deadline {
        if tripped_file.exists() {
            let out = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &target_pid])
                .output()
                .unwrap();
            let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !stat.is_empty() && !stat.starts_with('T') {
                resumed = true;
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    drop(watchdog);
    let _ = target.kill();
    let _ = target.wait();
    assert!(
        resumed,
        "detached watchdog did not trip and SIGCONT stopped target after backup PID SIGKILL"
    );
}

fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic>".to_string()
    }
}

fn spawn_test_child(dir: &Path, script: &str) -> Running {
    let stdout_path = dir.join("forgejo-web.stdout");
    let stderr_path = dir.join("forgejo-web.stderr");
    let stdout = std::fs::File::create(&stdout_path).unwrap();
    let stderr = std::fs::File::create(&stderr_path).unwrap();
    let child = Command::new("sh")
        .args(["-c", script])
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .unwrap();
    Running {
        child,
        stdout_path,
        stderr_path,
    }
}

#[tokio::test]
async fn start_forgejo_waits_for_http_api_readiness_past_closed_and_503_connections() {
    use std::io::{Read as _, Write as _};

    let td = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        // 1. Accepted TCP connection closed immediately before any HTTP response.
        let (conn1, _) = listener.accept().unwrap();
        drop(conn1);

        // 2. HTTP 503 while starting up.
        let (mut conn2, _) = listener.accept().unwrap();
        let mut buf = [0u8; 1024];
        let _ = conn2.read(&mut buf);
        conn2
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
        drop(conn2);

        // 3. HTTP 200 without a `version` field (not Forgejo API ready yet).
        let (mut conn3, _) = listener.accept().unwrap();
        let _ = conn3.read(&mut buf);
        conn3
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            .unwrap();
        drop(conn3);

        // 4. Real Forgejo `/api/v1/version` response with expected Authorization header.
        let (mut conn4, _) = listener.accept().unwrap();
        let mut req = Vec::new();
        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = conn4.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            req.extend_from_slice(&buf[..n]);
        }
        let req_text = String::from_utf8_lossy(&req);
        assert!(req_text.starts_with("GET /api/v1/version "), "{req_text}");
        assert!(
            req_text
                .to_ascii_lowercase()
                .contains("authorization: token test-admin-token"),
            "{req_text}"
        );
        let body = r#"{"version":"15.0.12"}"#;
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        conn4.write_all(reply.as_bytes()).unwrap();
    });

    let mut guard = spawn_test_child(td.path(), "exec sleep 30");
    let client = Client::new(&format!("http://127.0.0.1:{port}")).unwrap();
    wait_for_forgejo_ready(
        &mut guard,
        &client,
        "test-admin-token",
        Duration::from_secs(10),
    )
    .await;
    server.join().unwrap();
}

#[tokio::test]
async fn start_forgejo_reports_child_exit_and_logs_without_waiting_for_timeout() {
    let td = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let _server = std::thread::spawn(move || {
        while let Ok((conn, _)) = listener.accept() {
            drop(conn);
        }
    });

    let mut guard = spawn_test_child(
        td.path(),
        "echo 'stdout boot line'; echo 'stderr bind: address already in use' >&2; exit 7",
    );
    let client = Client::new(&format!("http://127.0.0.1:{port}")).unwrap();
    let start = Instant::now();
    let join_err = tokio::spawn(async move {
        wait_for_forgejo_ready(
            &mut guard,
            &client,
            "test-admin-token",
            FORGEJO_START_TIMEOUT,
        )
        .await;
    })
    .await
    .unwrap_err();
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "child exit should fail fast without waiting for 90s timeout"
    );
    let msg = panic_text(join_err.into_panic());
    assert!(msg.contains("exited"), "{msg}");
    assert!(msg.contains("stdout boot line"), "{msg}");
    assert!(msg.contains("stderr bind: address already in use"), "{msg}");
}

#[tokio::test]
async fn start_forgejo_timeout_preserves_transport_error_and_child_logs() {
    let td = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let _server = std::thread::spawn(move || {
        while let Ok((conn, _)) = listener.accept() {
            drop(conn);
        }
    });

    let mut guard = spawn_test_child(
        td.path(),
        "echo 'stdout still starting'; echo 'stderr still starting' >&2; exec sleep 30",
    );
    let client = Client::new(&format!("http://127.0.0.1:{port}")).unwrap();
    let join_err = tokio::spawn(async move {
        wait_for_forgejo_ready(
            &mut guard,
            &client,
            "test-admin-token",
            Duration::from_millis(350),
        )
        .await;
    })
    .await
    .unwrap_err();
    let msg = panic_text(join_err.into_panic());
    assert!(msg.contains("did not become HTTP-ready"), "{msg}");
    assert!(msg.contains("transport error: request failed"), "{msg}");
    assert!(msg.contains("still running"), "{msg}");
    assert!(msg.contains("stdout still starting"), "{msg}");
    assert!(msg.contains("stderr still starting"), "{msg}");
}
