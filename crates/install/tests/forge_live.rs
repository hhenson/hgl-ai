//! The forge profile against a real forge: the `forgejo` binary on `PATH` (the test is
//! skipped without one; the recipe step needs the tool, so a builder without it reports "not
//! run"). One forge is started from the rendered `app.ini`, provisioned, and then:
//!
//! - a fresh declarative inventory makes its repository, adopts the built-in owner team, creates
//!   a write team and label, and sends no writes on its second provision; a hand-changed protection is put back;
//! - a bridge host's token cannot move `main`, the lander's can, a builder's cannot write,
//!   and the owner's (an administrator) cannot move it either;
//! - `doctor` is clean, fails on a version behind the line's latest, fails on a token with
//!   a right outside its row, and fails when the protection names another user.

#![cfg(feature = "integration-tests")]

use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hgl_ai_config::{Forge, ForgeCredential, ForgeInstall, ForgeRole};
use hgl_ai_forge::http::{Boxed, Method, Reply, Request, Transport};
use hgl_ai_install::doctor::{Check, Level, forge_checks, forge_checks_with_inventory};
use hgl_ai_install::forge::api::{Client, Req};
use hgl_ai_install::forge::{adopt, attest, install, product_cmd, provision, render, scopes};
use hgl_ai_install::{Env, RealSystem, System};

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

/// The real transport for the forge's own paths, a canned listing for the releases URL.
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

struct RejectWrites(Arc<dyn Transport>);

impl Transport for RejectWrites {
    fn send<'a>(&'a self, request: Request<'a>) -> Boxed<'a, hgl_ai_forge::Result<Reply>> {
        if request.method != Method::Get {
            let msg = format!("a no-op provision attempted {request:?}");
            return Box::pin(async move {
                Err(hgl_ai_forge::Error::Response {
                    what: "forge request".into(),
                    msg,
                })
            });
        }
        self.0.send(request)
    }
}

fn reject_writes(url: &str) -> Client {
    let inner = Client::new(url).unwrap();
    let base = inner.base().to_string();
    let transport = Arc::new(RejectWrites(inner.transport().clone()));
    Client::with_transport(base, transport)
}

fn git(dir: &Path, home: &Path, token: Option<&str>, args: &[&str]) -> (bool, String) {
    let mut c = Command::new("git");
    if let Some(t) = token {
        c.args(["-c", &format!("http.extraHeader=Authorization: token {t}")]);
    }
    let out = c
        .args(["-c", "user.name=t", "-c", "user.email=t@users.invalid"])
        .args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    (
        out.status.success(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

fn token(sys: &RealSystem, f: &ForgeInstall, user: &str, name: &str, scopes: &str) -> String {
    let s = f.server.as_ref().unwrap();
    let out = sys
        .run(&product_cmd(
            f,
            s,
            &[
                "admin",
                "user",
                "generate-access-token",
                "--username",
                user,
                "--token-name",
                name,
                "--scopes",
                scopes,
                "--raw",
            ],
        ))
        .unwrap();
    assert!(out.ok(), "generate-access-token: {}", out.detail());
    out.stdout.trim().to_string()
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap().trim().to_string()
}

/// The failures, but for the context checks: they run this executable as `hgl-ai forge probe`,
/// which the test harness is not.
fn failures(checks: &[Check]) -> Vec<String> {
    failures_except(checks, "context")
}

/// [`failures`], also leaving out the checks whose name contains `skip`.
fn failures_except(checks: &[Check], skip: &str) -> Vec<String> {
    checks
        .iter()
        .filter(|c| c.level == Level::Fail && !c.name.contains("context") && !c.name.contains(skip))
        .map(Check::line)
        .collect()
}

#[tokio::test]
async fn a_real_forge_holds_each_row_and_doctor_sees_a_departure() {
    let Some(bin) = on_path("forgejo") else {
        eprintln!("skipped: no forgejo on PATH");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let me = String::from_utf8(Command::new("whoami").output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_string();
    let port = free_port();
    let data = root.join("data");
    // The host's own service manager knows a forge unit that is not this fixture's, and the
    // install is right to refuse it. The fixture asks a manager that has no such unit; the
    // production refusal is the unit tests' (the_unit_the_service_manager_has_loaded_...).
    let stub = root.join("no-service-manager");
    // `show` says the unit is not loaded; `cat` finds no files, as a manager with no such unit does.
    std::fs::write(
        &stub,
        "#!/bin/sh\ncase \"$1\" in\n  cat) echo 'No files found for forgejo.service.' >&2; exit 1 ;;\n  *) printf 'not-found\\n' ;;\nesac\n",
    )
    .unwrap();
    std::fs::set_permissions(&stub, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let f: ForgeInstall = toml::from_str(&format!(
        r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
url = "http://127.0.0.1:{port}"
owner = "fleet"
repos = ["one"]
code_owner = "owner"
binary = "{bin}"
[server]
listen = "127.0.0.1:{port}"
run_user = "{me}"
data_dir = "{data}"
download_base = "https://releases.invalid/download"
releases_url = "https://releases.invalid/api"
admin_token_file = "{data}/admin.token"
unit_dir = "{root}/units"
service_manager = "{root}/no-service-manager"
[[user]]
name = "lander"
role = "lander"
[[user]]
name = "bridge-a"
role = "bridge"
[[user]]
name = "builder-a"
role = "builder"
"#,
        bin = bin.display(),
        data = data.display(),
        root = root.display(),
    ))
    .unwrap();
    f.validate().unwrap();
    let s = f.server.as_ref().unwrap();
    let sys = RealSystem::new(
        Env::with_profile(
            root.join("config.toml"),
            hgl_ai_config::install::InstallProfile::legacy().clone(),
        )
        .unwrap(),
    );

    // The profile's own app.ini, with secrets the forge generates.
    for d in ["data", "repos", "tokens", "custom/conf", "log"] {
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
    // A forge that is not laid out as the profile would: its database and repositories are
    // elsewhere, which adoption must keep.
    let db = root.join("custom-db");
    let repos = root.join("custom-repos");
    std::fs::create_dir_all(&db).unwrap();
    std::fs::create_dir_all(&repos).unwrap();
    let ini = render::app_ini(&f, s, &secrets)
        .unwrap()
        .replace(
            &format!("PATH = {}/data/forge.db", data.display()),
            &format!("PATH = {}/forge.db", db.display()),
        )
        .replace(
            &format!("ROOT = {}/repos", data.display()),
            &format!("ROOT = {}", repos.display()),
        );
    assert!(ini.contains("custom-db") && ini.contains("custom-repos"));
    std::fs::write(render::ini_path(s), &ini).unwrap();
    let migrated = sys.run(&product_cmd(&f, s, &["migrate"])).unwrap();
    assert!(migrated.ok(), "migrate: {}", migrated.detail());
    let owner = sys
        .run(&product_cmd(
            &f,
            s,
            &[
                "admin",
                "user",
                "create",
                "--admin",
                "--username",
                "owner",
                "--email",
                "owner@users.invalid",
                "--random-password",
                "--must-change-password=false",
            ],
        ))
        .unwrap();
    assert!(owner.ok(), "create owner: {}", owner.detail());
    let admin = token(&sys, &f, "owner", "admin", "all");
    let admin_file = PathBuf::from(&s.admin_token_file);
    std::fs::write(&admin_file, format!("{admin}\n")).unwrap();
    sys.chmod(&admin_file, 0o600).unwrap();

    let start_server = || {
        let server = Running(
            Command::new(&bin)
                .args(["--config", &render::ini_path(s), "--work-path"])
                .arg(&data)
                .arg("web")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let start = Instant::now();
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(
                start.elapsed() < Duration::from_secs(90),
                "forge did not start"
            );
            std::thread::sleep(Duration::from_millis(250));
        }
        server
    };
    let server = start_server();
    let client = Client::new(&f.url).unwrap();

    // The documented prerequisite: the administrator creates the organization; install and
    // provision deliberately do not. There is no repository before the first provision.
    let organization = client
        .send(Req::with(
            "POST",
            "/admin/users/owner/orgs",
            &admin,
            r#"{"username":"fleet","visibility":"private"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(organization.status, 201, "{}", organization.body);
    let inventory: Forge = toml::from_str(
        r##"
statuses = ["linux"]
[teams.maintainers]
permission = "admin"
members = ["owner"]
[teams.owners]
permission = "admin"
members = ["owner"]
[teams.writers]
permission = "write"
members = ["bridge-a"]
[labels.ready]
color = "#0e8a16"
description = "Ready to take"
[repositories.one]
make = true
teams = ["writers"]
labels = ["ready"]
[repositories.one.protection]
merge_users = ["lander"]
merge_teams = ["maintainers"]
required_statuses = ["linux"]
require_up_to_date = true
required_approvals = 1
"##,
    )
    .unwrap();
    inventory.validate().unwrap();

    let lines = provision::provision_with_inventory(&sys, &f, &inventory, &client)
        .await
        .unwrap();
    assert!(
        lines.iter().any(|l| l.contains("protection created")),
        "{lines:?}"
    );
    assert!(lines.iter().any(|l| l == "repo one: created"), "{lines:?}");
    // The repository omits owners: Forgejo keeps the includes-all Owners team attached, and a
    // second run is reads only rather than repeatedly trying to detach it. Every other resource,
    // permission and protection is already exact too.
    provision::provision_with_inventory(&sys, &f, &inventory, &reject_writes(&f.url))
        .await
        .unwrap();
    let teams = client
        .send(Req::get("/orgs/fleet/teams?limit=50&page=1", &admin))
        .await
        .unwrap()
        .json()
        .unwrap();
    let teams = teams.as_array().unwrap();
    assert_eq!(
        teams
            .iter()
            .filter(|t| t["name"].as_str() == Some("Owners"))
            .count(),
        1,
        "the built-in Owners team is adopted, not duplicated: {teams:?}"
    );
    assert!(
        teams.iter().any(|t| t["name"].as_str() == Some("writers")),
        "the write team with repository units exists: {teams:?}"
    );
    let rule = client
        .send(Req::get("/repos/fleet/one/branch_protections/main", &admin))
        .await
        .unwrap();
    let rule = rule.json().unwrap();
    assert_eq!(rule["required_approvals"], 1);
    assert_eq!(rule["block_on_outdated_branch"], true);
    assert_ne!(
        rule["enable_status_check"], true,
        "statuses are not enforced yet"
    );

    // The rows, by real pushes.
    let t = |u: &str| read(&data.join("tokens").join(u));
    let (lander, bridge, builder) = (t("lander"), t("bridge-a"), t("builder-a"));
    let url = format!("http://127.0.0.1:{port}/fleet/one.git");
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let (ok, o) = git(root, root, Some(&builder), &["clone", &url, "work"]);
    assert!(ok, "a builder reads: {o}");
    std::fs::write(work.join("f.txt"), "x").unwrap();
    git(&work, root, None, &["add", "f.txt"]);
    let (ok, o) = git(&work, root, None, &["commit", "-m", "x"]);
    assert!(ok, "{o}");
    let push = |who: &str, to: &str| git(&work, root, Some(who), &["push", &url, to]).0;
    assert!(
        push(&bridge, "HEAD:refs/heads/task-bridge"),
        "a bridge pushes a task branch"
    );
    assert!(
        !push(&bridge, "HEAD:refs/heads/main"),
        "a bridge host's token cannot move main"
    );
    assert!(
        !push(&builder, "HEAD:refs/heads/task-builder"),
        "a builder's token cannot write"
    );
    assert!(
        !push(&admin, "HEAD:refs/heads/main"),
        "the owner's token is off the landing path"
    );
    assert!(
        push(&lander, "HEAD:refs/heads/main"),
        "the lander's token moves main"
    );
    let (_, pushed) = git(&work, root, None, &["rev-parse", "HEAD"]);
    let pushed = pushed.trim().to_string();

    // doctor on the provisioned forge.
    let version = client.send(Req::get("/version", &admin)).await.unwrap();
    let running = version.json().unwrap()["version"]
        .as_str()
        .unwrap()
        .to_string();
    let latest = |v: &str| format!(r#"[{{"tag_name":"v{v}"}}]"#);
    let http = wrapped(&f.url, latest(running.split('+').next().unwrap()));
    let ok = forge_checks_with_inventory(&sys, &f, &inventory, &http).await;
    assert!(failures(&ok).is_empty(), "a fresh forge is clean: {ok:#?}");

    // A version behind.
    let behind = wrapped(&f.url, latest("15.99.0"));
    let behind = forge_checks_with_inventory(&sys, &f, &inventory, &behind).await;
    assert!(
        failures(&behind)
            .iter()
            .any(|l| l.contains("forge version") && l.contains("behind")),
        "{behind:#?}"
    );

    // The forge's own record of every token's scopes (the authoritative check): clean now.
    let recorded = scopes::recorded_tokens(&sys, s).unwrap();
    assert!(
        recorded
            .iter()
            .any(|t| t.user == "bridge-a" && !t.scopes.is_empty()),
        "the token table is read as the check expects: {recorded:?}"
    );
    scopes::check(&sys, &f).unwrap();

    // A token with a right outside its row (a bridge token that can make organisations).
    let over = token(
        &sys,
        &f,
        "bridge-a",
        "over",
        "read:user,write:repository,write:issue,write:organization",
    );
    let over_file = root.join("over.token");
    std::fs::write(&over_file, format!("{over}\n")).unwrap();
    sys.chmod(&over_file, 0o600).unwrap();
    let issuer_seed = read(&data.join("attest.seed"));
    let issuer = nkeys::KeyPair::from_seed(&issuer_seed).unwrap();
    let mut held = f.clone();
    held.attestation_key = Some(issuer.public_key());
    held.server = None;
    held.users.clear();
    held.credential = Some(ForgeCredential {
        user: "bridge-a".into(),
        role: ForgeRole::Bridge,
        file: over_file.display().to_string(),
    });
    // The record shows it too, whoever holds the token.
    // The attestation of that token is the forge's own record of it: it names the excess.
    let recorded = scopes::recorded_tokens(&sys, s).unwrap();
    let over_row = recorded
        .iter()
        .find(|t| t.user == "bridge-a" && t.name == "over")
        .expect("the over-scoped token is in the forge's table");
    std::fs::write(
        attest::beside(&over_file),
        attest::render(
            &over,
            "bridge-a",
            ForgeRole::Bridge,
            &over_row.scopes,
            &issuer,
        )
        .unwrap(),
    )
    .unwrap();
    let e = scopes::check(&sys, &f).unwrap_err();
    assert!(
        e.contains("bridge-a") && e.contains("write:organization"),
        "{e}"
    );
    let c = forge_checks(&sys, &held, &http).await;
    let bad = failures(&c);
    assert!(
        bad.len() == 1
            && bad[0].contains("beyond the bridge row")
            && bad[0].contains("write:organization"),
        "{c:#?}"
    );
    held.credential.as_mut().unwrap().file = data.join("tokens/bridge-a").display().to_string();
    let c = forge_checks(&sys, &held, &http).await;
    assert!(
        failures(&c).is_empty(),
        "the provisioned token is exactly its row: {c:#?}"
    );

    // The protection tampered with: another user may push; provisioning puts it back.
    let tamper = client
        .send(Req::with(
            "PATCH",
            "/repos/fleet/one/branch_protections/main",
            &admin,
            r#"{"push_whitelist_usernames":["lander","bridge-a"]}"#,
        ))
        .await
        .unwrap();
    assert!(tamper.ok(), "{}", tamper.body);
    let c = forge_checks_with_inventory(&sys, &f, &inventory, &http).await;
    assert!(
        failures_except(&c, "forge token scopes").iter().any(|l| {
            l.contains("forge protection one") && l.contains("push_whitelist_usernames")
        }),
        "{c:#?}"
    );
    provision::provision_with_inventory(&sys, &f, &inventory, &client)
        .await
        .unwrap();
    let c = forge_checks_with_inventory(&sys, &f, &inventory, &http).await;
    assert!(
        failures_except(&c, "forge token scopes").is_empty(),
        "{c:#?}"
    );

    // A configured extra push user (hgl-ai#3294) stays: the forge's own record of it passes
    // the check, and a second run writes nothing. Without the setting it is taken away again.
    let mut extra = inventory.clone();
    let one = extra.repositories.get_mut("one").unwrap();
    one.protection.push_users = vec!["bridge-a".into()];
    provision::provision_with_inventory(&sys, &f, &extra, &client)
        .await
        .unwrap();
    provision::provision_with_inventory(&sys, &f, &extra, &reject_writes(&f.url))
        .await
        .unwrap();
    let c = forge_checks_with_inventory(&sys, &f, &extra, &http).await;
    assert!(
        failures_except(&c, "forge token scopes").is_empty(),
        "{c:#?}"
    );
    provision::provision_with_inventory(&sys, &f, &inventory, &client)
        .await
        .unwrap();
    let c = forge_checks_with_inventory(&sys, &f, &inventory, &http).await;
    assert!(
        failures_except(&c, "forge token scopes").is_empty(),
        "{c:#?}"
    );

    // A label changed by hand is named with the repository and the field, and provisioning
    // puts it back.
    let labels = client
        .send(Req::get("/repos/fleet/one/labels?limit=50&page=1", &admin))
        .await
        .unwrap()
        .json()
        .unwrap();
    let label = labels
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["name"].as_str() == Some("ready"))
        .unwrap();
    let label_id = label["id"].as_i64().unwrap();
    let tamper = client
        .send(Req::with(
            "PATCH",
            format!("/repos/fleet/one/labels/{label_id}"),
            &admin,
            r##"{"name":"ready","color":"#000000","description":"Ready to take"}"##,
        ))
        .await
        .unwrap();
    assert!(tamper.ok(), "{}", tamper.body);
    let c = forge_checks_with_inventory(&sys, &f, &inventory, &http).await;
    let lines = failures_except(&c, "forge token scopes");
    assert!(
        lines.iter().any(|l| {
            l.contains("forge labels one") && l.contains("ready") && l.contains("color")
        }),
        "{c:#?}"
    );
    provision::provision_with_inventory(&sys, &f, &inventory, &client)
        .await
        .unwrap();
    let c = forge_checks_with_inventory(&sys, &f, &inventory, &http).await;
    assert!(
        failures_except(&c, "forge token scopes").is_empty(),
        "{c:#?}"
    );

    // A team's membership changed by hand is named, and provisioning puts it back.
    let teams = client
        .send(Req::get("/orgs/fleet/teams?limit=50&page=1", &admin))
        .await
        .unwrap()
        .json()
        .unwrap();
    let team_id = teams
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"].as_str() == Some("maintainers"))
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    let tamper = client
        .send(Req::with(
            "DELETE",
            format!("/teams/{team_id}/members/owner"),
            &admin,
            "{}",
        ))
        .await
        .unwrap();
    assert!(tamper.ok(), "{}", tamper.body);
    let c = forge_checks_with_inventory(&sys, &f, &inventory, &http).await;
    let lines = failures_except(&c, "forge token scopes");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("forge teams") && l.contains("maintainers") && l.contains("owner")),
        "{c:#?}"
    );
    provision::provision_with_inventory(&sys, &f, &inventory, &client)
        .await
        .unwrap();
    let c = forge_checks_with_inventory(&sys, &f, &inventory, &http).await;
    assert!(
        failures_except(&c, "forge token scopes").is_empty(),
        "{c:#?}"
    );

    // Adoption through a restart: the file the forge runs from is accepted as it is, and the
    // restarted forge still has its repository, its users and its protection.
    drop(server);
    let text = std::fs::read_to_string(render::ini_path(s)).unwrap();
    assert_eq!(text, ini, "nothing rewrote app.ini");
    assert!(
        install::adoption_check(&sys, &f).unwrap(),
        "the installer adopts this forge"
    );
    assert_eq!(adopt::problems(&text, &f, s), Vec::<String>::new());
    let _again = start_server();
    // Listening is not serving: wait until the restarted forge answers a request (transport
    // errors are retried here; a status is never retried, so the assertions below stand).
    let ready = Instant::now();
    loop {
        match client.send(Req::get("/version", &admin)).await {
            Ok(r) if r.status == 200 => break,
            // An answer that is not ready is a failure now, not a reason to wait: only a
            // connection that does not yet work is retried.
            Ok(r) => panic!("the restarted forge answered {} to GET /version", r.status),
            Err(e) => assert!(
                ready.elapsed() < Duration::from_secs(90),
                "the restarted forge never answered: {e}"
            ),
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let repo = client
        .send(Req::get("/repos/fleet/one", &admin))
        .await
        .unwrap();
    assert_eq!(repo.status, 200, "the repository survived the restart");
    let rule = client
        .send(Req::get("/repos/fleet/one/branch_protections/main", &admin))
        .await
        .unwrap();
    assert_eq!(rule.status, 200, "the protection survived the restart");
    // The populated repository, through Git as well as its API record.
    let after = root.join("after");
    let (ok, o) = git(root, root, Some(&builder), &["clone", &url, "after"]);
    assert!(ok, "a clone after the restart: {o}");
    assert_eq!(
        std::fs::read_to_string(after.join("f.txt")).unwrap(),
        "x",
        "the pushed file survived the restart"
    );
    let (_, head) = git(&after, root, None, &["rev-parse", "HEAD"]);
    assert_eq!(head.trim(), pushed, "main is the commit the lander pushed");
    let c = forge_checks_with_inventory(&sys, &f, &inventory, &http).await;
    assert!(
        failures_except(&c, "forge token scopes").is_empty(),
        "{c:#?}"
    );
    assert!(
        std::fs::read_dir(&db).unwrap().count() > 0 && db.join("forge.db").exists(),
        "the custom database is the one in use"
    );
}
