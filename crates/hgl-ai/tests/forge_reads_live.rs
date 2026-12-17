//! Integration tier (hgl-ai#1220): a fleet of one Forgejo-served and one GitHub-served
//! repository, run as the binary against a live `nats-server -js`, a throwaway loopback
//! Forgejo (`forgejo` on `PATH` or `HGL_FORGEJO_BIN`; skipped, with the reason printed,
//! without it) and a scripted `gh` that logs each launch, its arguments and environment.
//!
//! Each forge profile reads with its own token: the Forgejo repository is private to the
//! forge's account, so only its profile token reads it, and that token is in no `gh` launch.
//! The GitHub sign-in is checked only where GitHub is asked.
//! The landing cases reuse this fleet with a Forgejo-only inventory and GitHub down.

#![cfg(feature = "integration-tests")]

#[path = "forge_reads_live/landing.rs"]
mod landing;

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use hgl_ai_bus::Bus;
use hgl_ai_install::forge::api::{Client, Req};
use serde_json::{Value, json};

const GITHUB_TOKEN: &str = "github-fixture-token";
const BETA_HEAD: &str = "7777777777777777777777777777777777777777";

struct Running(Child);
impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn forgejo_bin() -> Option<PathBuf> {
    if let Some(b) = std::env::var_os("HGL_FORGEJO_BIN") {
        return Some(PathBuf::from(b));
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join("forgejo"))
        .find(|p| p.is_file())
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn forgejo(bin: &Path, ini: &Path, work: &Path, args: &[&str]) -> String {
    let out = Command::new(bin)
        .arg("--config")
        .arg(ini)
        .arg("--work-path")
        .arg(work)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "forgejo {}: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn secret(bin: &Path, name: &str) -> String {
    let out = Command::new(bin)
        .args(["generate", "secret", name])
        .output()
        .unwrap();
    assert!(out.status.success(), "generate secret {name}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A loopback forge: the process, its web root and the account `acme`'s token.
fn start_forge(bin: &Path, dir: &Path) -> (Running, String, String) {
    let port = free_port();
    let data = dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let ini = dir.join("app.ini");
    let web = format!("http://127.0.0.1:{port}");
    std::fs::write(
        &ini,
        format!(
            "APP_NAME = scratch\nRUN_MODE = prod\nWORK_PATH = {w}\n\n\
             [server]\nPROTOCOL = http\nHTTP_ADDR = 127.0.0.1\nHTTP_PORT = {port}\n\
             ROOT_URL = {web}/\nDISABLE_SSH = true\nOFFLINE_MODE = true\n\
             LFS_START_SERVER = false\nAPP_DATA_PATH = {d}\n\n\
             [database]\nDB_TYPE = sqlite3\nPATH = {d}/forge.db\n\n\
             [repository]\nROOT = {w}/repos\nDEFAULT_BRANCH = main\n\n\
             [security]\nINSTALL_LOCK = true\nSECRET_KEY = {sk}\nINTERNAL_TOKEN = {it}\n\n\
             [oauth2]\nJWT_SECRET = {jwt}\n\n\
             [service]\nDISABLE_REGISTRATION = true\nREQUIRE_SIGNIN_VIEW = true\n\n\
             [mailer]\nENABLED = false\n\n[actions]\nENABLED = false\n\n\
             [session]\nPROVIDER = file\n\n[log]\nMODE = console\nLEVEL = warn\n",
            w = dir.display(),
            d = data.display(),
            sk = secret(bin, "SECRET_KEY"),
            it = secret(bin, "INTERNAL_TOKEN"),
            jwt = secret(bin, "JWT_SECRET"),
        ),
    )
    .unwrap();
    forgejo(bin, &ini, dir, &["migrate"]);
    forgejo(
        bin,
        &ini,
        dir,
        &[
            "admin",
            "user",
            "create",
            "--admin",
            "--username",
            "acme",
            "--email",
            "acme@users.invalid",
            "--random-password",
            "--must-change-password=false",
        ],
    );
    let token = forgejo(
        bin,
        &ini,
        dir,
        &[
            "admin",
            "user",
            "generate-access-token",
            "--username",
            "acme",
            "--token-name",
            "scratch",
            "--scopes",
            "all",
            "--raw",
        ],
    );
    let server = Running(
        Command::new(bin)
            .arg("--config")
            .arg(&ini)
            .arg("--work-path")
            .arg(dir)
            .arg("web")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // A watchdog on the forge's start, not a deadline under test.
    let t = Instant::now();
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            t.elapsed() < Duration::from_secs(120),
            "the forge did not start"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    (server, web, token)
}

async fn send(client: &Client, req: Req) -> Value {
    let what = format!("{req:?}");
    let reply = client.send(req).await.unwrap();
    assert!(reply.ok(), "{what}: HTTP {} {}", reply.status, reply.body);
    reply.json().unwrap_or(Value::Null)
}

/// A private repository `alpha` with one open pull request; its number and head.
async fn alpha_with_a_pull_request(web: &str, token: &str) -> (u64, String) {
    let client = Client::new(web).unwrap();
    send(
        &client,
        Req::with(
            "POST",
            "/user/repos",
            token,
            r#"{"name":"alpha","auto_init":true,"default_branch":"main","private":true}"#,
        ),
    )
    .await;
    // "fn a() {}\n"
    send(
        &client,
        Req::with(
            "POST",
            "/repos/acme/alpha/contents",
            token,
            r#"{"branch":"main","new_branch":"codex/1-x","message":"add a",
                "files":[{"operation":"create","path":"src/a.rs","content":"Zm4gYSgpIHt9Cg=="}]}"#,
        ),
    )
    .await;
    let pr = send(
        &client,
        Req::with(
            "POST",
            "/repos/acme/alpha/pulls",
            token,
            r#"{"title":"A change","body":"","head":"codex/1-x","base":"main"}"#,
        ),
    )
    .await;
    (
        pr["number"].as_u64().unwrap(),
        pr["head"]["sha"].as_str().unwrap().to_owned(),
    )
}

/// The GitHub batch answer for `beta`: one open pull request.
fn beta_batch() -> Value {
    json!({"data": {
        "rateLimit": {"cost": 1, "remaining": 4900, "resetAt": "2100-01-01T00:00:00Z", "limit": 5000},
        "r0": {"name": "beta", "pullRequests": {"totalCount": 1, "nodes": [{
            "number": 7, "isDraft": false, "headRefOid": BETA_HEAD,
            "headRefName": "codex/7-x", "baseRefName": "main",
            "updatedAt": "2026-12-01T00:00:00Z", "url": "https://github.com/acme/beta/pull/7",
            "reviewThreads": {"totalCount": 0, "nodes": []},
            "early": {"nodes": []}, "late": {"nodes": []}, "reviews": {"nodes": []},
            "commits": {"nodes": [{"commit": {"oid": BETA_HEAD, "statusCheckRollup": null}}]}
        }]}}
    }})
}

/// The GitHub backlog answer for `beta`: no issues.
fn beta_backlog() -> Value {
    let empty = json!({"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": []});
    json!({"data": {
        "rateLimit": {"cost": 1, "remaining": 4899, "resetAt": "2100-01-01T00:00:00Z", "limit": 5000},
        "r0": {"open": {"totalCount": 0}, "labels": {"nodes": []},
               "legacyPriority": empty, "legacyReady": empty, "priority": empty, "claimable": empty},
        "opened0": {"issueCount": 0}, "closed0": {"issueCount": 0}
    }})
}

/// The GitHub intake answer for `beta`'s issues and pull requests: nothing changed.
fn beta_intake() -> Value {
    let empty =
        json!({"items": {"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": []}});
    json!({"data": {
        "rateLimit": {"cost": 1, "remaining": 4898, "resetAt": "2100-01-01T00:00:00Z", "limit": 5000},
        "r0": empty, "r1": empty
    }})
}

/// `gh`: logs each launch (arguments, then environment) to `gh.log`; with `github-down`
/// present every call fails, `auth status` included; else it answers the sign-in check
/// the batch, backlog and intake reads, and refuses anything else.
const GH: &str = r#"#!/bin/sh
dir=$(dirname "$0")
{
  printf 'launch'
  for a in "$@"; do printf ' [%s]' "$a"; done
  printf '\n'
  env | sed 's/^/  env /'
} >> "$dir/gh.log"
[ -e "$dir/github-down" ] && { echo "HTTP 503: GitHub is down" >&2; exit 1; }
[ "$1" = auth ] && exit 0
case "$*" in
  "api --hostname github.com graphql "*"query=query CoordinatorScan("*)
    cat "$dir/batch.json"
    exit 0 ;;
  "api --hostname github.com graphql "*"query=query Backlog("*)
    cat "$dir/backlog.json"
    exit 0 ;;
  "api --hostname github.com graphql "*"query=query Intake("*)
    cat "$dir/intake.json"
    exit 0 ;;
esac
echo "HTTP 404: unscripted" >&2
exit 1
"#;

struct Fleet {
    _hub: hgl_ai_test_hub::TestHub,
    _forge: Running,
    hub_url: String,
    hub_token: String,
    review_token: String,
    dir: tempfile::TempDir,
    config: PathBuf,
    forge_token: String,
    alpha: (u64, String),
}

impl Fleet {
    async fn bus(&self) -> Bus {
        Bus::connect_with(
            &self.hub_url,
            hgl_ai_bus::parse_credential(&self.hub_token).unwrap(),
        )
        .await
        .unwrap()
    }

    async fn start() -> Option<Fleet> {
        hgl_ai_test_hub::nats_server(true)?;
        let Some(bin) = forgejo_bin() else {
            eprintln!("skipped: no forgejo binary (PATH or HGL_FORGEJO_BIN)");
            return None;
        };
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let root = dir.path();
        use hgl_ai_install::{
            nats::{Auth, render_conf},
            users::{Registry, Role},
        };
        let mut users = Registry::default();
        let hub_token = users.issue("admin", Role::Admin, false).unwrap();
        let review_token = users.issue("review", Role::Seat, false).unwrap();
        let lander = users.issue("lander", Role::Lander, false).unwrap();
        let coord = users.issue("routing", Role::Coord, false).unwrap();
        users.issue("operator", Role::Controller, false).unwrap();
        let server = root.join("server");
        std::fs::create_dir_all(server.join("review-authority")).unwrap();
        let env = hgl_ai_install::Env::with_profile(
            server.join("server.toml"),
            hgl_ai_config::install::InstallProfile::legacy().clone(),
        )
        .unwrap();
        users
            .save(&hgl_ai_install::RealSystem::new(env), &server)
            .unwrap();
        std::fs::create_dir_all(root.join("hub/store")).unwrap();
        let conf = render_conf(
            "127.0.0.1",
            0,
            &root.join("hub/store"),
            &Auth::Users(&users),
        );
        let hub = hgl_ai_test_hub::HubOptions::conf(conf)
            .dir(root.join("hub"))
            .log_file(root.join("nats.log"))
            .start();
        let forge_dir = root.join("forge");
        std::fs::create_dir_all(&forge_dir).unwrap();
        let (forge, web, forge_token) = start_forge(&bin, &forge_dir);
        let alpha = alpha_with_a_pull_request(&web, &forge_token).await;

        let secret = |name: &str, text: &str| {
            use std::os::unix::fs::PermissionsExt as _;
            let p = root.join(name);
            std::fs::write(&p, text).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
            p.display().to_string()
        };
        let mut cfg = hgl_ai_config::Config::new("test-host");
        secret("landing.cred", &lander);
        secret("routing.cred", &coord);
        cfg.hub.url = hub.url().to_string();
        cfg.hub.token_file = secret("hub.token", &hub_token);
        cfg.paths.data_dir = root.join("data").display().to_string();
        cfg.paths.work_root = root.join("work").display().to_string();
        cfg.github.owner = "acme".into();
        cfg.github.repos = vec!["alpha".into(), "beta".into()];
        cfg.github.wrapper = "beta".into();
        cfg.github.token_file = Some(secret("github.token", GITHUB_TOKEN));
        cfg.github
            .profile_tokens
            .insert("local".into(), secret("forge.token", &forge_token));
        cfg.forge = Some(
            toml::from_str(&format!(
                r#"
default_profile = "github"
[profiles.github]
provider = "github"
owner = "acme"
web_base = "https://github.com"
api_base = "https://api.github.com"
clone_url = "https://github.com/{{owner}}/{{repo}}.git"
[profiles.local]
provider = "forgejo"
owner = "acme"
web_base = "{web}"
api_base = "{web}/api/v1"
clone_url = "{web}/{{owner}}/{{repo}}.git"
[repos.alpha]
profile = "local"
"#
            ))
            .unwrap(),
        );
        cfg.validate().unwrap();
        let config = root.join("config.toml");
        cfg.save(&config).unwrap();
        std::fs::write(root.join("batch.json"), beta_batch().to_string()).unwrap();
        std::fs::write(root.join("backlog.json"), beta_backlog().to_string()).unwrap();
        std::fs::write(root.join("intake.json"), beta_intake().to_string()).unwrap();
        {
            use std::os::unix::fs::PermissionsExt as _;
            let gh = root.join("gh");
            std::fs::write(&gh, GH).unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let fleet = Fleet {
            hub_url: hub.url().to_string(),
            _hub: hub,
            _forge: forge,
            hub_token,
            review_token,
            dir,
            config,
            forge_token,
            alpha,
        };
        ok(&fleet.run(&["init"]));
        Some(fleet)
    }

    fn command(&self, config: &Path, args: &[&str]) -> Command {
        let path = format!("{}:/usr/bin:/bin", self.dir.path().display());
        let mut command = Command::new(env!("CARGO_BIN_EXE_hgl-ai"));
        command
            .arg("--config")
            .arg(config)
            .args(args)
            .env("PATH", path)
            .env_remove("HGL_AI_SEAT")
            .env_remove("HGL_AI_CONFIG")
            .env_remove("HGL_AI_HUB_CREDENTIAL")
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .stdin(Stdio::null());
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(&self.config, args).output().unwrap()
    }

    /// The `gh` launches since the last call, each with its arguments and environment.
    fn launches(&self) -> Vec<String> {
        let log = self.dir.path().join("gh.log");
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        let mut out: Vec<String> = Vec::new();
        for line in text.lines() {
            if line.starts_with("launch") {
                out.push(String::new());
            }
            if let Some(last) = out.last_mut() {
                last.push_str(line);
                last.push('\n');
            }
        }
        out
    }

    fn github_down(&self, down: bool) {
        let flag = self.dir.path().join("github-down");
        if down {
            std::fs::write(flag, "").unwrap();
        } else {
            let _ = std::fs::remove_file(flag);
        }
    }

    fn edit(&self, f: impl FnOnce(&mut hgl_ai_config::Config)) {
        let mut cfg = hgl_ai_config::Config::load(&self.config).unwrap();
        f(&mut cfg);
        cfg.save(&self.config).unwrap();
    }

    /// No launch carries the forge token; each one that asks GitHub carries GitHub's.
    #[track_caller]
    fn check_launches(&self, launches: &[String]) {
        for launch in launches {
            assert!(
                !launch.contains(&self.forge_token),
                "the Forgejo token reached gh"
            );
            assert!(
                launch.contains(&format!("  env GH_TOKEN={GITHUB_TOKEN}\n")),
                "{}",
                launch.lines().next().unwrap_or_default()
            );
        }
    }
}

fn text(o: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

#[track_caller]
fn ok(o: &Output) -> String {
    assert_eq!(o.status.code(), Some(0), "{}", text(o));
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[tokio::test]
async fn each_forge_profile_reads_with_its_own_token_and_github_is_asked_only_for_its_repositories()
{
    let Some(fleet) = Fleet::start().await else {
        return;
    };
    let _ = fleet.launches();
    let (pr, head) = fleet.alpha.clone();
    let pr = pr.to_string();

    // One coordinator round writes both repositories' rows to `prs`.
    let round = fleet.run(&["gh", "coord", "run", "--once"]);
    let launches = fleet.launches();
    let asked: Vec<&str> = launches
        .iter()
        .map(|l| l.lines().next().unwrap_or_default())
        .collect();
    assert_eq!(round.status.code(), Some(0), "{}{asked:#?}", text(&round));
    assert!(
        asked.iter().any(|l| l.contains("query CoordinatorScan(")),
        "the GitHub repository was read through gh"
    );
    fleet.check_launches(&launches);
    let bus = fleet.bus().await;
    let prs = bus.state_get("prs").await.unwrap().unwrap().value;
    let row = |repo: &str, number: &str| {
        prs.lines().any(|l| {
            let mut cols = l.split_whitespace();
            cols.next() == Some(repo) && cols.next() == Some(number)
        })
    };
    assert!(row("alpha", &pr), "the Forgejo row: {prs}");
    assert!(row("beta", "7"), "the GitHub row: {prs}");
    // The conflict check fetched the private Forgejo repository with its own token, not
    // through `gh`'s credential helper.
    assert!(prs.contains("# conflicts 0 checked 1\n"), "{prs}");
    assert!(
        !asked.iter().any(|l| l.contains("git-credential")),
        "{asked:#?}"
    );

    // The Forgejo repository's commands answer the same with every GitHub call failing.
    let tier = ["gh", "tier", "alpha", &pr, &head];
    let merge = ["gh", "merge-if-clean", "alpha", &pr, &head, "--dry-run"];
    let up = [fleet.run(&tier), fleet.run(&merge)];
    fleet.check_launches(&fleet.launches());
    fleet.github_down(true);
    let down = [fleet.run(&tier), fleet.run(&merge)];
    let _ = fleet.launches();
    for (up, down) in up.iter().zip(&down) {
        assert_eq!(up.status.code(), down.status.code(), "{}", text(down));
        assert_eq!(up.stdout, down.stdout, "{}", text(down));
    }
    let answered = ok(&up[0]);
    assert!(answered.contains(&format!("alpha #{pr} at ")), "{answered}");
    assert!(!text(&down[1]).contains("signed in"), "{}", text(&down[1]));
    // A GitHub-served repository still checks the sign-in first.
    let beta = fleet.run(&["gh", "tier", "beta", "7", BETA_HEAD]);
    assert!(!beta.status.success());
    assert!(
        fleet.launches()[0].starts_with("launch [auth] [status]"),
        "{}",
        text(&beta)
    );
    fleet.github_down(false);

    // The Forgejo repository's commands open no GitHub credential: a missing GitHub token
    // file changes nothing for them, and no `gh` runs.
    let github_token = fleet.dir.path().join("github.token");
    let moved = fleet.dir.path().join("github.token.away");
    std::fs::rename(&github_token, &moved).unwrap();
    let without = [fleet.run(&tier), fleet.run(&merge)];
    assert!(fleet.launches().is_empty(), "no gh launch");
    for (up, without) in up.iter().zip(&without) {
        assert_eq!(up.status.code(), without.status.code(), "{}", text(without));
        assert_eq!(up.stdout, without.stdout, "{}", text(without));
    }
    std::fs::rename(&moved, &github_token).unwrap();

    // A Forgejo profile with no token file is refused at start, naming the key to add.
    fleet.edit(|cfg| {
        cfg.github.profile_tokens.clear();
    });
    for args in [&["gh", "coord", "run", "--once"][..], &tier[..]] {
        let refused = fleet.run(args);
        assert!(!refused.status.success());
        assert!(
            text(&refused).contains("[github.profile_tokens] local = "),
            "{}",
            text(&refused)
        );
    }
    assert!(fleet.launches().is_empty(), "refused before any read");
}
