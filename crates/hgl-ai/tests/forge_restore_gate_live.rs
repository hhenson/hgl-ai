//! Cross-crate live drill connecting FORGE-15 post-restore orphan recovery
//! (`hgl_ai_install::forge::reconcile`) with the real `hgl_ai_gh::gate` receipt and merge gate.

#![cfg(feature = "integration-tests")]

use std::collections::BTreeMap;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use hgl_ai_bus::Bus;
use hgl_ai_config::{Config, ForgeInstall, RepoGate};
use hgl_ai_gh::Settings;
use hgl_ai_gh::exec::{Gh, Output};
use hgl_ai_gh::gate::{self, Kind as GateKind, Opts, Pr};
use hgl_ai_install::forge::api::{Client, Http, Req};
use hgl_ai_install::forge::{backup, product_cmd, provision, reconcile, render, staging};
use hgl_ai_install::{Env, RealSystem, System, nats};
use hgl_ai_proto::{Family, Kind, Note, ReceiptKind, ReviewReceipt, Seat, Verdict};

struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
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

fn start_forgejo(bin: &Path, data: &Path, port: u16, ini_path: &str) -> Running {
    let child = Command::new(bin)
        .args(["--config", ini_path, "--work-path"])
        .arg(data)
        .arg("web")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let guard = Running(child);
    let start = Instant::now();
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(start.elapsed() < Duration::from_secs(90));
        std::thread::sleep(Duration::from_millis(200));
    }
    guard
}

fn start_nats(bin: &Path, conf_path: &Path, store_dir: &Path, port: u16) -> Running {
    std::fs::create_dir_all(store_dir).unwrap();
    let _ = std::fs::remove_file(nats::pid_path(store_dir));
    let conf = nats::render_conf("127.0.0.1", port, store_dir, &nats::Auth::Token("drilltok"));
    std::fs::write(conf_path, conf).unwrap();
    let child = Command::new(bin)
        .args(["-c", &conf_path.display().to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let guard = Running(child);
    let start = Instant::now();
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(start.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(100));
    }
    guard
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

struct GateBridgeGh {
    main_sha: String,
    head_sha: String,
    pr_json: serde_json::Value,
    diff_text: String,
}

impl Gh for GateBridgeGh {
    async fn exec(&self, args: Vec<String>, _stdin: Option<Vec<u8>>) -> hgl_ai_gh::Result<Output> {
        let joined = args.join(" ");
        let with_headers = args.iter().any(|a| a == "-i");
        let wrap = |body: String| {
            let stdout = if with_headers {
                format!("HTTP/1.1 200 OK\r\n\r\n{body}")
            } else {
                body
            };
            Output {
                ok: true,
                stdout,
                stderr: String::new(),
            }
        };
        if joined.contains("graphql") {
            return Ok(wrap(
                r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[{"isResolved":true}]}}}}}"#
                    .into(),
            ));
        }
        if joined.contains("application/vnd.github.v3.diff") {
            return Ok(wrap(self.diff_text.clone()));
        }
        if joined.contains("/files") {
            return Ok(wrap(
                r#"[{"filename":"f1.txt","status":"added","additions":1,"deletions":0,"changes":1}]"#
                    .into(),
            ));
        }
        if joined.contains("/comments") {
            return Ok(wrap("[]".into()));
        }
        if joined.contains("pulls?state=open") {
            return Ok(wrap("[]".into()));
        }
        if joined.contains(&format!("compare/{}...{}", self.main_sha, self.head_sha)) {
            return Ok(wrap(format!(
                r#"{{"ahead_by":1,"commits":[{{"sha":"{}"}}],"files":[{{"filename":"f1.txt","status":"added"}}]}}"#,
                self.head_sha
            )));
        }
        if joined.contains("compare/") {
            return Ok(wrap(r#"{"ahead_by":0,"commits":[],"files":[]}"#.into()));
        }
        if joined.contains("git/ref/heads/main") {
            return Ok(wrap(format!(
                r#"{{"object":{{"sha":"{}"}}}}"#,
                self.main_sha
            )));
        }
        if joined.contains("git/commits/") {
            return Ok(wrap(format!(
                r#"{{"sha":"{}","parents":[{{"sha":"{}"}}]}}"#,
                self.head_sha, self.main_sha
            )));
        }
        if joined.contains("check-runs") {
            return Ok(wrap(r#"{"check_runs":[]}"#.into()));
        }
        if joined.contains("/status") {
            return Ok(wrap(r#"{"statuses":[]}"#.into()));
        }
        if joined.contains("/pulls/") {
            return Ok(wrap(self.pr_json.to_string()));
        }
        Ok(wrap("{}".into()))
    }
}

async fn spawn_split_route_proxy(
    forge_port: u16,
    fail_first_unarchive: Arc<AtomicBool>,
    hit_web_prefix: Arc<AtomicBool>,
) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let fail_first = Arc::clone(&fail_first_unarchive);
            let hit_web = Arc::clone(&hit_web_prefix);
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(4096);
                let mut tmp = [0u8; 2048];
                let header_end = loop {
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                    let n = match client.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.len() > 64 * 1024 {
                        return;
                    }
                };
                let head_str = String::from_utf8_lossy(&buf[..header_end]);
                let mut lines = head_str.split("\r\n");
                let req_line = lines.next().unwrap_or("");
                let mut parts = req_line.splitn(3, ' ');
                let method = parts.next().unwrap_or("");
                let target = parts.next().unwrap_or("");
                let version = parts.next().unwrap_or("HTTP/1.1");

                let rewritten_target = if method == "GET"
                    && target == "/custom-api/v1/repos/fleet/one"
                    && fail_first.swap(false, Ordering::SeqCst)
                {
                    let _ = client
                        .write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    return;
                } else if let Some(rest) = target.strip_prefix("/custom-api/v1") {
                    format!("/api/v1{rest}")
                } else if let Some(rest) = target.strip_prefix("/custom-git") {
                    rest.to_string()
                } else {
                    if target.starts_with("/custom-web") {
                        hit_web.store(true, Ordering::SeqCst);
                    }
                    let _ = client
                        .write_all(
                            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    return;
                };

                let mut out_hdr = format!("{method} {rewritten_target} {version}\r\n");
                for h in lines {
                    if h.is_empty() {
                        continue;
                    }
                    if h.to_ascii_lowercase().starts_with("connection:") {
                        continue;
                    }
                    out_hdr.push_str(h);
                    out_hdr.push_str("\r\n");
                }
                out_hdr.push_str("Connection: close\r\n\r\n");

                let Ok(mut upstream) =
                    tokio::net::TcpStream::connect(("127.0.0.1", forge_port)).await
                else {
                    return;
                };
                if upstream.write_all(out_hdr.as_bytes()).await.is_err() {
                    return;
                }
                if header_end < buf.len() && upstream.write_all(&buf[header_end..]).await.is_err() {
                    return;
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });
    port
}

#[tokio::test]
async fn recovered_pr_is_blocked_by_real_gate_until_fresh_proto19_receipt() {
    let forgejo_bin = on_path("forgejo").expect("forgejo binary on PATH");
    let nats_bin = on_path("nats-server").expect("nats-server binary on PATH");
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    let nats_port = free_port();
    let forge_port = free_port();
    let me = String::from_utf8(Command::new("whoami").output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_string();
    let data = root.join("forge");
    let hub_store = root.join("hub-store");
    let mirror_dir = root.join("second-host/mirror/fleet/one.git");
    let off_host_dumps = root.join("second-host/dumps");
    let work_root = root.join("reconcile-work");
    let nats_conf = root.join("nats.conf");
    std::fs::create_dir_all(&work_root).unwrap();
    std::fs::create_dir_all(&off_host_dumps).unwrap();
    let stub = root.join("no-service-manager");
    std::fs::write(&stub, "#!/bin/sh\nprintf 'not-found\\n'\n").unwrap();
    std::fs::set_permissions(&stub, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    let mut cfg = Config::new("drill");
    cfg.github.owner = "fleet".into();
    cfg.github.repos = vec!["one".into()];
    cfg.github.gate.insert(
        "one".into(),
        RepoGate {
            review_receipt: true,
            verdicts_skip_paths: vec![".*".into()],
            ..RepoGate::default()
        },
    );
    cfg.paths.data_dir = root.join("cli-data").display().to_string();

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
[backup]
mirror_url = "{root}/second-host/mirror/fleet/{{repo}}.git"
off_host_dir = "{dumps}"
"#,
        bin = forgejo_bin.display(),
        data = data.display(),
        root = root.display(),
        stub = stub.display(),
        dumps = off_host_dumps.display(),
    ))
    .unwrap();
    f.validate().unwrap();
    let s = f.server.as_ref().unwrap();
    let b = f.backup.as_ref().unwrap();
    let cfg_path = root.join("config.toml");
    std::fs::write(&cfg_path, "").unwrap();
    let sys = RealSystem::new(Env::from_process(cfg_path).unwrap());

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
    sys.write(&PathBuf::from(&s.admin_token_file), admin.as_bytes(), 0o600)
        .unwrap();

    let mut forge_proc = start_forgejo(&forgejo_bin, &data, forge_port, &ini_path);

    let client = Client::new(&f.url).unwrap();
    let made = client
        .send(Req::with(
            "POST",
            "/user/repos",
            &admin,
            r#"{"name":"one","auto_init":true,"default_branch":"main","private":true}"#,
        ))
        .await
        .unwrap();
    assert_eq!(made.status, 201);
    provision::provision(&sys, &f, &client).await.unwrap();

    let mut nats_proc = start_nats(&nats_bin, &nats_conf, &hub_store, nats_port);
    let bus = connect_bus(nats_port).await;
    bus.provision().await.unwrap();
    let lander_tok = read(&data.join("tokens/lander"));
    let bridge_tok = read(&data.join("tokens/bridge-a"));
    let forge_git_url = format!("http://127.0.0.1:{forge_port}/fleet/one.git");
    let mirror_url = b.mirror_url_for("fleet", "one");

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

    // Baseline backup BEFORE PR #1 is opened or reviewed.
    bus.state_put("pre-restore-anchor", "present")
        .await
        .unwrap();
    backup::backup_at(&sys, &f, Some(&hub_store), chrono::Utc::now()).unwrap();
    let latest0: backup::LatestDump =
        serde_json::from_str(&read(&off_host_dumps.join("latest.json"))).unwrap();

    // PR #1 receives a PROTO-19 receipt and is staged on mirror, then host loses BOTH stores to latest0.
    git(&work, None, &["checkout", "-B", "feat-1"]);
    std::fs::write(work.join("f1.txt"), "gate drill\n").unwrap();
    git(&work, None, &["add", "f1.txt"]);
    git(&work, None, &["commit", "-m", "feat 1"]);
    let h1 = git(&work, None, &["rev-parse", "HEAD"]);
    git(
        &work,
        Some(&bridge_tok),
        &["push", &forge_git_url, "feat-1"],
    );
    let pr_resp = client
        .send(Req::with(
            "POST",
            "/repos/fleet/one/pulls",
            &bridge_tok,
            r#"{"title":"feat 1","head":"feat-1","base":"main"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(pr_resp.status, 201);
    let pr1 = pr_resp.json().unwrap()["number"].as_u64().unwrap();

    let old_receipt = ReviewReceipt {
        kind: ReceiptKind::Review,
        repo: "one".into(),
        pr: pr1,
        head: h1.clone(),
        main: c0.clone(),
        review_base: None,
        reviewer: Seat::new("r-claude").unwrap(),
        family: Family::Claude,
        model: "claude-opus-4-1".into(),
        verdict: Verdict::Clean,
        evidence: "reviewed original PR".into(),
        limitations: String::new(),
        findings: vec![],
        disputes: BTreeMap::new(),
    };
    let mut old_note = Note::new(
        Seat::new("r-claude").unwrap(),
        Seat::new("controller").unwrap(),
        Kind::Receipt,
        serde_json::to_string(&old_receipt).unwrap(),
    );
    old_note.repo = Some("one".into());
    old_note.issue = pr1;
    old_note.head = Some(h1.clone());
    bus.send(&old_note).await.unwrap();

    git(&work, None, &["checkout", "--detach", &c0]);
    git(
        &work,
        None,
        &["merge", "--no-ff", "-m", "Merge #1", "feat-1"],
    );
    let m1 = git(&work, None, &["rev-parse", "HEAD"]);
    staging::push_staged_ref(&sys, &work, &mirror_url, &m1, "1").unwrap();

    // Restore both stores to baseline and reconcile.
    drop(forge_proc);
    drop(nats_proc);
    backup::restore_from_dump(
        &sys,
        &f,
        &off_host_dumps.join(&latest0.forge_dump),
        latest0
            .hub_store
            .as_deref()
            .map(|n| off_host_dumps.join(n))
            .as_deref(),
        Some(&hub_store),
    )
    .unwrap();
    nats_proc = start_nats(&nats_bin, &nats_conf, &hub_store, nats_port);
    let bus = connect_bus(nats_port).await;
    bus.provision().await.unwrap();
    forge_proc = start_forgejo(&forgejo_bin, &data, forge_port, &ini_path);
    let client = Client::new(&f.url).unwrap();

    let fail_first_unarchive = Arc::new(AtomicBool::new(true));
    let hit_web_prefix = Arc::new(AtomicBool::new(false));
    let proxy_port = spawn_split_route_proxy(
        forge_port,
        Arc::clone(&fail_first_unarchive),
        Arc::clone(&hit_web_prefix),
    )
    .await;

    let hub_token_file = root.join("hub.token");
    std::fs::write(&hub_token_file, "drilltok\n").unwrap();
    std::fs::set_permissions(
        &hub_token_file,
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    let cli_cfg_path = root.join("cli-reconcile.toml");
    let cli_cfg_toml = format!(
        r#"host = "drill"
[paths]
work_root = "{cli_work}"
data_dir = "{cli_data}"
[hub]
url = "nats://127.0.0.1:{nats_port}"
token_file = "{hub_token}"
[github]
owner = "fleet"
repos = ["one"]
branch_prefix = "codex/"
wrapper = "w"
controller = "chief"
[forge]
default_profile = "internal"
[forge.profiles.internal]
provider = "forgejo"
owner = "fleet"
web_base = "http://127.0.0.1:{proxy_port}/custom-web"
api_base = "http://127.0.0.1:{proxy_port}/custom-api/v1"
clone_url = "http://127.0.0.1:{proxy_port}/custom-git/{{owner}}/{{repo}}.git"
[forge_install]
profile = "internal"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
owner = "fleet"
repos = ["one"]
binary = "{bin}"
[forge_install.server]
listen = "127.0.0.1:{forge_port}"
run_user = "{me}"
data_dir = "{data}"
download_base = "https://releases.invalid/download"
releases_url = "https://releases.invalid/api"
admin_token_file = "{data}/admin.token"
unit_dir = "{root}/units"
service_manager = "{stub}"
[[forge_install.user]]
name = "lander"
role = "lander"
[[forge_install.user]]
name = "bridge-a"
role = "bridge"
[forge_install.backup]
mirror_url = "{root}/second-host/mirror/fleet/{{repo}}.git"
off_host_dir = "{dumps}"
"#,
        cli_work = root.join("cli-work").display(),
        cli_data = root.join("cli-data").display(),
        hub_token = hub_token_file.display(),
        bin = forgejo_bin.display(),
        data = data.display(),
        root = root.display(),
        stub = stub.display(),
        dumps = off_host_dumps.display(),
    );
    std::fs::write(&cli_cfg_path, &cli_cfg_toml).unwrap();

    // Verify `hgl-ai state get` reads the restored anchor from the authenticated hub cleanly.
    let hgl_ai_bin = env!("CARGO_BIN_EXE_hgl-ai");
    let state_out = tokio::process::Command::new(hgl_ai_bin)
        .args([
            "--config",
            &cli_cfg_path.display().to_string(),
            "state",
            "get",
            "pre-restore-anchor",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        state_out.status.success(),
        "state get failed: {}{}",
        String::from_utf8_lossy(&state_out.stdout),
        String::from_utf8_lossy(&state_out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&state_out.stdout).trim(), "present");

    // First CLI `hgl-ai forge reconcile` fails at `ensure_repo_unarchived` (injected 503 after acquiring lease):
    let first_cli = tokio::process::Command::new(hgl_ai_bin)
        .args([
            "--config",
            &cli_cfg_path.display().to_string(),
            "--json",
            "forge",
            "reconcile",
            "--repo",
            "one",
        ])
        .output()
        .await
        .unwrap();
    let first_err = String::from_utf8_lossy(&first_cli.stderr);
    assert!(
        !first_cli.status.success() && first_err.contains("503"),
        "first CLI reconcile should fail at injected archive 503, got stdout={} stderr={first_err}",
        String::from_utf8_lossy(&first_cli.stdout),
    );

    // Immediate retry (no wait!) must NOT collide with a leaked landing lease, must connect to the
    // authenticated JetStream hub, and must use distinct `api_base` + `clone_url` (never `web_base`)!
    let retry_cli = tokio::process::Command::new(hgl_ai_bin)
        .args([
            "--config",
            &cli_cfg_path.display().to_string(),
            "--json",
            "forge",
            "reconcile",
            "--repo",
            "one",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        retry_cli.status.success(),
        "immediate CLI retry failed (exit {:?}):\nstdout: {}\nstderr: {}",
        retry_cli.status.code(),
        String::from_utf8_lossy(&retry_cli.stdout),
        String::from_utf8_lossy(&retry_cli.stderr)
    );
    assert!(
        !hit_web_prefix.load(Ordering::SeqCst),
        "reconcile CLI hit web_base prefix instead of distinct api_base/clone_url"
    );
    let rep: reconcile::ReconcileReport = serde_json::from_slice(&retry_cli.stdout).unwrap();
    assert_eq!(rep.recovered_prs.len(), 1);
    let rec = &rep.recovered_prs[0];
    assert_eq!(rec.branch, "recovered/1");
    assert_eq!(rec.head, h1);

    // Record restored authorship for recovered PR so gate evaluates receipt policy cleanly.
    bus.state_put(
        &format!("authors.one.{}", rec.pr),
        &format!("task {}\nfamily gpt w19 gpt-5.3\n", rec.pr),
    )
    .await
    .unwrap();

    let mut pr_json = client
        .send(Req::get(
            format!("/repos/fleet/one/pulls/{}", rec.pr),
            &admin,
        ))
        .await
        .unwrap()
        .json()
        .unwrap();
    pr_json["mergeable_state"] = serde_json::json!("clean");
    pr_json["mergeable"] = serde_json::json!(true);
    pr_json["changed_files"] = serde_json::json!(1);

    let gh = GateBridgeGh {
        main_sha: c0.clone(),
        head_sha: rec.head.clone(),
        pr_json: pr_json.clone(),
        diff_text: "diff --git a/f1.txt b/f1.txt\nnew file mode 100644\n+gate drill\n".into(),
    };
    let settings = Settings::from_config(&cfg).unwrap();
    let pr = Pr::from_rest(&pr_json).unwrap();
    let opts = Opts {
        closes: Some(rec.pr),
        ..Opts::default()
    };

    // 1. Before issuing a fresh PROTO-19 receipt on rec.pr: gate MUST refuse (`Blocked`)!
    assert!(
        gate::receipts(&bus, &settings, "one", rec.pr)
            .await
            .unwrap()
            .is_empty(),
        "recovered PR must have zero prior receipts"
    );
    let before = gate::evaluate(
        &gh,
        &settings,
        Some(&bus),
        "one",
        rec.pr,
        &rec.head,
        pr.clone(),
        &opts,
        false,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        before.kind(),
        GateKind::Blocked,
        "recovered PR must be Blocked without fresh receipt: {}",
        before.line
    );

    // 2. Publish fresh valid PROTO-19 ReviewReceipt targeting rec.pr + rec.head + c0: gate accepts!
    let fresh_receipt = ReviewReceipt {
        kind: ReceiptKind::Review,
        repo: "one".into(),
        pr: rec.pr,
        head: rec.head.clone(),
        main: c0.clone(),
        review_base: None,
        reviewer: Seat::new("r-claude").unwrap(),
        family: Family::Claude,
        model: "claude-opus-4-1".into(),
        verdict: Verdict::Clean,
        evidence: "reviewed recovered PR at exact head".into(),
        limitations: String::new(),
        findings: vec![],
        disputes: BTreeMap::new(),
    };
    let mut fresh_note = Note::new(
        Seat::new("r-claude").unwrap(),
        Seat::new("controller").unwrap(),
        Kind::Receipt,
        serde_json::to_string(&fresh_receipt).unwrap(),
    );
    fresh_note.repo = Some("one".into());
    fresh_note.issue = rec.pr;
    fresh_note.head = Some(rec.head.clone());
    bus.send(&fresh_note).await.unwrap();

    let after = gate::evaluate(
        &gh,
        &settings,
        Some(&bus),
        "one",
        rec.pr,
        &rec.head,
        pr,
        &opts,
        false,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(
        after.kind(),
        GateKind::WouldMerge,
        "recovered PR must pass gate after fresh PROTO-19 receipt: {}",
        after.line
    );

    // 3. Cover a renamed controller against real `Progress` record shape (`by` present, `sender` absent).
    git(&work, None, &["checkout", "-b", "feat-2", &c0]);
    std::fs::write(work.join("f2.txt"), "renamed controller\n").unwrap();
    git(&work, None, &["add", "f2.txt"]);
    git(&work, None, &["commit", "-m", "feat-2"]);
    let h2 = git(&work, None, &["rev-parse", "HEAD"]);
    git(&work, None, &["checkout", "--detach", &c0]);
    git(
        &work,
        None,
        &["merge", "--no-ff", "-m", "Merge #2", "feat-2"],
    );
    let m2 = git(&work, None, &["rev-parse", "HEAD"]);
    git(
        &work,
        None,
        &["push", &mirror_url, &format!("{m2}:refs/heads/main")],
    );
    staging::push_staged_ref(&sys, &work, &mirror_url, &m2, "2").unwrap();

    let mut progress = hgl_ai_gh::intent::progress::Progress::intent_by(
        &h2,
        hgl_ai_gh::intent::Lander::Controller,
    );
    progress.branch = Some("codex/q77-renamed-ctrl".into());
    progress.task = Some(77);
    progress.notes_at = Some("20261203T120000Z".into());
    progress.landed_body = Some("Landed one #2 via renamed controller.".into());
    progress.done = vec!["landed.log".into(), "main".into()];
    let mut progress_json = serde_json::to_value(&progress).unwrap();
    progress_json
        .as_object_mut()
        .unwrap()
        .insert("merge".into(), serde_json::json!(m2));
    assert_eq!(progress_json["by"], serde_json::json!("controller"));
    assert!(
        !progress_json.as_object().unwrap().contains_key("sender"),
        "real Progress record must omit sender"
    );
    bus.state_put("landing.one.2", &progress_json.to_string())
        .await
        .unwrap();

    let landed_cli = tokio::process::Command::new(hgl_ai_bin)
        .args([
            "--config",
            &cli_cfg_path.display().to_string(),
            "--json",
            "forge",
            "reconcile",
            "--repo",
            "one",
        ])
        .output()
        .await
        .unwrap();
    assert!(
        landed_cli.status.success(),
        "renamed-controller reconcile failed (exit {:?}):\nstdout: {}\nstderr: {}",
        landed_cli.status.code(),
        String::from_utf8_lossy(&landed_cli.stdout),
        String::from_utf8_lossy(&landed_cli.stderr)
    );
    let broadcast_notes = bus
        .read_notes(&[Seat::broadcast()], 1, 200, Duration::ZERO)
        .await
        .unwrap();
    let landed_note = broadcast_notes
        .iter()
        .find(|d| d.note.kind == Kind::Landed && d.note.base.as_deref() == Some(m2.as_str()))
        .expect("reconcile must emit Kind::Landed for m2");
    assert_eq!(landed_note.note.sender, Seat::new("chief").unwrap());
    assert_eq!(landed_note.note.issue, 77);
    assert_eq!(landed_note.note.pr, Some(2));
    assert_eq!(landed_note.note.head.as_deref(), Some(h2.as_str()));
    assert_eq!(
        landed_note.note.branch.as_deref(),
        Some("codex/q77-renamed-ctrl")
    );
    assert_eq!(landed_note.note.created_at, "20261203T120000Z");
    assert_eq!(
        landed_note.note.body.trim_end(),
        "Landed one #2 via renamed controller."
    );

    drop(forge_proc);
    drop(nats_proc);
}
