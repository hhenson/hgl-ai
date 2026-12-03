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

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use hgl_ai_bus::Bus;
use hgl_ai_config::ForgeInstall;
use hgl_ai_install::doctor::{self, Level};
use hgl_ai_install::forge::api::{Boxed, Client, Http, Reply, Req, Target};
use hgl_ai_install::forge::{backup, product_cmd, provision, reconcile, render, staging};
use hgl_ai_install::{Env, RealSystem, System, nats};
use hgl_ai_proto::{Family, Seat, TaskKey, TreeRecord};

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

struct Wrapped {
    inner: Client,
    listing: String,
}

impl Http for Wrapped {
    fn send(&self, req: Req) -> Boxed<'_, Result<Reply, String>> {
        if matches!(req.target, Target::Absolute(_)) {
            let body = self.listing.clone();
            return Box::pin(async move { Ok(Reply { status: 200, body }) });
        }
        self.inner.send(req)
    }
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
        assert!(
            start.elapsed() < Duration::from_secs(90),
            "forgejo did not start"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    guard
}

fn start_nats(bin: &Path, conf_path: &Path, store_dir: &Path, port: u16) -> Running {
    std::fs::create_dir_all(store_dir).unwrap();
    let pid_file = nats::pid_path(store_dir);
    let _ = std::fs::remove_file(&pid_file);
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
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "nats-server did not start"
        );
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
    let Some(nats_bin) = on_path("nats-server") else {
        eprintln!("skipped: no nats-server on PATH");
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
    let nats_port = free_port();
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
    let sys = RealSystem::new(Env::from_process(root.join("config.toml")).unwrap());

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

    let mut nats_proc = start_nats(&nats_bin, &nats_conf, &hub_store, nats_port);
    let bus = connect_bus(nats_port).await;
    bus.provision().await.unwrap();

    let mut forge_proc = start_forgejo(&forgejo_bin, &data, forge_port, &ini_path);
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
        .unwrap();
    assert_eq!(made.status, 201, "{}", made.body);
    let patched = client
        .send(Req::with(
            "PATCH",
            "/repos/fleet/one",
            &admin,
            r#"{"allow_manual_merge":true}"#,
        ))
        .await
        .unwrap();
    assert!(
        patched.ok(),
        "PATCH repo: {} {}",
        patched.status,
        patched.body
    );
    provision::provision(&sys, &f, &client).await.unwrap();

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
    let http_doc = Wrapped {
        inner: Client::new(&f.url).unwrap(),
        listing: format!(r#"[{{"tag_name":"v{running_ver}"}}]"#),
    };

    // ---- 1. Backup & doctor 2-hour age check ----
    let t0 = DateTime::parse_from_rfc3339("2026-12-03T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    backup::backup_at(&sys, &f, Some(&hub_store), t0).unwrap();
    let ok_checks =
        doctor::forge_checks_at(&sys, &f, &http_doc, t0 + chrono::Duration::minutes(90)).await;
    let backup_ok = ok_checks.iter().find(|c| c.name == "forge backup").unwrap();
    assert_eq!(backup_ok.level, Level::Ok, "{backup_ok:?}");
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
    drop(nats_proc);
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
    nats_proc = start_nats(&nats_bin, &nats_conf, &hub_store, nats_port);
    let bus = connect_bus(nats_port).await;
    staging::set_reconcile_fence(&bus, "one", "restored after crash before main")
        .await
        .unwrap();
    forge_proc = start_forgejo(&forgejo_bin, &data, forge_port, &ini_path);
    let client = Client::new(&f.url).unwrap();

    // Nothing lands before the reconcile pass ends.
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
        },
        || async { Ok(()) },
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(refused.contains("reconcile"), "{refused}");

    let numbering = reconcile::default_numbering(&sys, &f);
    let rep1 = reconcile::reconcile_repo(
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
        },
    )
    .await
    .unwrap();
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
    drop(nats_proc);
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
    nats_proc = start_nats(&nats_bin, &nats_conf, &hub_store, nats_port);
    let bus = connect_bus(nats_port).await;
    staging::set_reconcile_fence(&bus, "one", "restored after main moved before ack")
        .await
        .unwrap();
    forge_proc = start_forgejo(&forgejo_bin, &data, forge_port, &ini_path);
    let client = Client::new(&f.url).unwrap();

    let numbering = reconcile::default_numbering(&sys, &f);
    let rep2 = reconcile::reconcile_repo(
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
    assert_eq!(pr3, 3);
    bus.state_put(
        "prs",
        &format!("one\t{pr3}\t{h3}\topen\tok\t0\tpass\t20261203T103100Z\n"),
    )
    .await
    .unwrap();
    let m3 = make_merge(&work, &m2, "feat-3", "Merge PR #3");
    staging::push_staged_ref(&sys, &work, &mirror_url, &m3, &staging::pr_change_id(pr3)).unwrap();

    // Lose BOTH forge DB and hub store back to T3!
    drop(forge_proc);
    drop(nats_proc);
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
    nats_proc = start_nats(&nats_bin, &nats_conf, &hub_store, nats_port);
    let bus = connect_bus(nats_port).await;
    staging::set_reconcile_fence(&bus, "one", "restored both stores before PR #3")
        .await
        .unwrap();
    forge_proc = start_forgejo(&forgejo_bin, &data, forge_port, &ini_path);
    let client = Client::new(&f.url).unwrap();

    let numbering = reconcile::default_numbering(&sys, &f);
    let rep3 = reconcile::reconcile_repo(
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
        },
    )
    .await
    .unwrap();
    assert_eq!(rep3.main_sha, m2, "orphan was not landed unreviewed");
    assert_eq!(rep3.recovered_prs.len(), 1, "{rep3:?}");
    let rec = &rep3.recovered_prs[0];
    assert_eq!(rec.branch, "recovered/3");
    assert_eq!(rec.head, h3);
    assert!(rec.pr > 3, "numbered above staged PR #3: {}", rec.pr);
    let rec_pr = get_pr(&client, &admin, "fleet", "one", rec.pr).await;
    assert_eq!(rec_pr["state"], "open");
    assert!(rec_pr["title"].as_str().unwrap().contains("[recovered]"));

    // PC-10 restart: re-running reconcile while recovered PR is still open must NOT open a second PR.
    let rep3_again = reconcile::reconcile_repo(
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
        },
    )
    .await
    .unwrap();
    assert_eq!(rep3_again.recovered_prs.len(), 1);
    assert_eq!(rep3_again.recovered_prs[0].pr, rec.pr);

    // Land the recovered PR cleanly and verify staged ref 3 is cleaned up on next reconcile or delete.
    let m3_rec = make_merge(&work, &m2, "feat-3", "Merge recovered PR");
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

    // ---- 5. Landing, merged PR, issue newer than dump + numbering + GitHub release newer than dump ----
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

    let t4 = t0 + chrono::Duration::minutes(40);
    backup::backup_at(&sys, &f, Some(&hub_store), t4).unwrap();
    let latest4: backup::LatestDump =
        serde_json::from_str(&read(&off_host_dumps.join("latest.json"))).unwrap();

    // After T4: PR #4b (open in T4 dump) lands, PR #5 opens & lands, issue #6 opens, GitHub releases.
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
    assert_eq!(issue6, 7);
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
        assign_done_seq: None,
    })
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

    // Lose forge DB back to T4 (keeping the newer hub store and second host's main = M5).
    drop(forge_proc);
    backup::restore_from_dump(
        &sys,
        &f,
        &off_host_dumps.join(&latest4.forge_dump),
        None,
        None,
    )
    .unwrap();
    staging::set_reconcile_fence(&bus, "one", "restored forge DB to T4")
        .await
        .unwrap();
    forge_proc = start_forgejo(&forgejo_bin, &data, forge_port, &ini_path);
    let client = Client::new(&f.url).unwrap();

    let numbering = reconcile::default_numbering(&sys, &f);
    let rep4 = reconcile::reconcile_repo(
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
        },
    )
    .await
    .unwrap();

    assert_eq!(rep4.main_sha, m5);
    assert_eq!(rep4.public_sha.as_deref(), Some(g1.as_str()));
    assert!(rep4.closed_landed_prs.contains(&pr4b), "{rep4:?}");
    assert!(rep4.deleted_staged_refs.contains(&"3".to_string()));
    assert_eq!(rep4.max_recorded_number, issue6);
    let missing_nums: Vec<u64> = rep4.missing_from_db.iter().map(|m| m.number).collect();
    assert!(missing_nums.contains(&pr5), "{rep4:?}");
    assert!(missing_nums.contains(&issue6), "{rep4:?}");

    // Verify release-back.one was reconciled from GitHub's G1.
    let rb_entry = bus.build_get("release-back.one").await.unwrap().unwrap();
    let rb: serde_json::Value = serde_json::from_slice(&rb_entry.value).unwrap();
    assert_eq!(
        rb["confirmed"]["release_commit"].as_str(),
        Some(g1.as_str())
    );
    assert_eq!(rb["confirmed"]["fork_commit"].as_str(), Some(m5.as_str()));
    assert_eq!(rb["confirmed"]["history"].as_str(), Some("full"));

    // Verify next issue opened on Forgejo gets number > issue6 (specifically 8)!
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
        next_num > issue6,
        "next issue must be > {issue6}, got {next_num}"
    );

    // ---- 6. `cannot satisfy` stops the pass and keeps the fence ----
    staging::set_reconcile_fence(&bus, "one", "recheck cannot satisfy")
        .await
        .unwrap();
    let cant = reconcile::CannotSatisfyNumbering::new("provider cannot raise counter");
    let stopped = reconcile::reconcile_repo(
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
    let stopped_missing = reconcile::reconcile_repo(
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

    drop(forge_proc);
    drop(nats_proc);
}
