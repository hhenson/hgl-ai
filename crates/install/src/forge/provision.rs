//! `hgl-ai forge provision`: the forge's users, their tokens and permissions, and the
//! protection of the main branch, made to match `[forge]` (FORGE-4). Every step looks
//! first and acts only when the forge differs, so a run stopped anywhere is finished by
//! the next, and two runs cannot overlap (a lock in the data directory).

use hgl_ai_config::{ForgeInstall, ForgeRole, ForgeServer};
use serde_json::json;

use super::api::{Http, Reply, Req};
use super::rights::row;
use super::{admin_token, product_cmd, token_from_output, token_path};
use crate::sys::System;
use crate::{Error, Result, io_at, other, run_ok};

/// The part of a branch protection this install owns: pushes and merges are whitelisted to
/// `lander` alone, no team and no deploy key, and administrators are bound, so the owner's
/// token is off the landing path. An existing rule is changed in these fields only.
pub fn landing_fields(lander: &str) -> serde_json::Value {
    json!({
        "enable_push": true,
        "enable_push_whitelist": true,
        "push_whitelist_usernames": [lander],
        "push_whitelist_teams": [],
        "push_whitelist_deploy_keys": false,
        "enable_merge_whitelist": true,
        "merge_whitelist_usernames": [lander],
        "merge_whitelist_teams": [],
        "apply_to_admins": true,
    })
}

/// A new rule for `branch`: the landing fields and nothing else (the forge's defaults: no
/// approvals, no status checks). Another rule's approvals, checks and signing are never touched.
pub fn protection_body(branch: &str, lander: &str) -> serde_json::Value {
    let mut v = landing_fields(lander);
    v["rule_name"] = json!(branch);
    v["branch_name"] = json!(branch);
    v
}

/// The address of `user`'s placeholder mail account: the forge needs one, nothing is sent.
fn placeholder_email(user: &str) -> String {
    format!("{user}@users.invalid")
}

/// Scopes of `role`'s token, as the forge's command takes them.
pub fn scope_list(role: ForgeRole) -> String {
    row(role).scopes.join(",")
}

fn refused(req: &str, r: &Reply) -> Error {
    other(format!("{req}: the forge answered {}", r.status))
}

/// Send `req`; in a dry run only reads are sent, and a write is answered as done.
async fn call(http: &dyn Http, dry: bool, req: Req) -> Result<Reply> {
    let line = format!("{req:?}");
    if dry && req.method != "GET" {
        return Ok(Reply {
            status: 200,
            body: String::new(),
        });
    }
    http.send(req)
        .await
        .map_err(|e| other(format!("{line}: {e}")))
}

/// Provision the forge. The lines say what was found and what changed; never a token.
pub async fn provision(sys: &dyn System, f: &ForgeInstall, http: &dyn Http) -> Result<Vec<String>> {
    let s = f.server.as_ref().ok_or_else(|| {
        other("no [forge.server] on this host: provision runs on the forge's host")
    })?;
    let admin = admin_token(sys, f)?;
    let lander = f
        .lander()
        .ok_or_else(|| other("[forge] has no lander user"))?;
    let dry = sys.dry_run();
    let mut out = Vec::new();
    // One provision at a time; the lock goes with its holder.
    let lock_path = std::path::Path::new(&s.data_dir).join("provision.lock");
    let _lock = sys.lock_exclusive(&lock_path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            other("another `forge provision` is running")
        } else {
            io_at(&lock_path)(e)
        }
    })?;
    for u in &f.users {
        ensure_user(sys, f, s, http, &admin, &u.name, u.role, &mut out).await?;
    }
    for repo in &f.repos {
        let path = format!("/repos/{}/{repo}", f.owner());
        let r = call(http, dry, Req::get(path, &admin)).await?;
        if r.status == 404 {
            out.push(format!(
                "repo {repo}: absent; skipped (the import makes it, then run this again)"
            ));
            continue;
        }
        if !r.ok() {
            return Err(refused(&format!("GET /repos/{}/{repo}", f.owner()), &r));
        }
        for u in &f.users {
            if let Some(perm) = row(u.role).permission {
                set_permission(http, dry, &admin, f.owner(), repo, &u.name, perm).await?;
            }
        }
        if let Some(owner) = f.code_owner.as_deref() {
            code_owner(http, dry, &admin, f.owner(), repo, owner, &mut out).await?;
        }
        out.push(format!("repo {repo}: collaborators set"));
        protect(
            http,
            dry,
            &admin,
            f.owner(),
            repo,
            &f.main_branch,
            lander,
            &mut out,
        )
        .await?;
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
async fn ensure_user(
    sys: &dyn System,
    f: &ForgeInstall,
    s: &ForgeServer,
    http: &dyn Http,
    admin: &str,
    name: &str,
    role: ForgeRole,
    out: &mut Vec<String>,
) -> Result<()> {
    let dry = sys.dry_run();
    let r = call(http, dry, Req::get(format!("/users/{name}"), admin)).await?;
    match r.status {
        200 => out.push(format!("user {name} ({role}): present")),
        404 => {
            run_ok(
                sys,
                &product_cmd(
                    f,
                    s,
                    &[
                        "admin",
                        "user",
                        "create",
                        "--username",
                        name,
                        "--email",
                        &placeholder_email(name),
                        "--random-password",
                        "--must-change-password=false",
                    ],
                ),
            )?;
            out.push(format!("user {name} ({role}): created"));
        }
        _ => return Err(refused(&format!("GET /users/{name}"), &r)),
    }
    let file = token_path(s, name);
    let file = sys.env().expand(&file.display().to_string());
    if sys.exists(&file) {
        out.push(format!("token {name}: {} present", file.display()));
        return Ok(());
    }
    // The token's name is new each time: a run stopped between the forge making the token
    // and the file holding it leaves one token nobody can read, and the next run makes
    // another.
    let token_name = format!("hgl-ai-{}", short_nonce());
    let scopes = scope_list(role);
    let made = run_ok(
        sys,
        &product_cmd(
            f,
            s,
            &[
                "admin",
                "user",
                "generate-access-token",
                "--username",
                name,
                "--token-name",
                &token_name,
                "--scopes",
                &scopes,
                "--raw",
            ],
        ),
    )?;
    if sys.dry_run() {
        out.push(format!("token {name}: would be issued and written"));
        return Ok(());
    }
    let token = token_from_output(&made.stdout)
        .ok_or_else(|| other(format!("token {name}: the forge's output was not a token")))?;
    if let Some(dir) = file.parent() {
        sys.mkdir(dir).map_err(io_at(dir))?;
        sys.chmod(dir, 0o700).map_err(io_at(dir))?;
    }
    sys.write(&file, format!("{token}\n").as_bytes(), 0o600)
        .map_err(io_at(&file))?;
    // The forge's own record of what it just issued, bound to the token: what a consuming host
    // needs to know the token's whole scope list.
    let attest = super::attest::beside(&file);
    let attested = match super::scopes::recorded_tokens(sys, s) {
        Ok(rows) => match rows.iter().find(|r| r.user == name && r.name == token_name) {
            Some(r) => {
                let text = super::attest::render(&token, name, role, &r.scopes);
                sys.write(&attest, text.as_bytes(), 0o644)
                    .map_err(io_at(&attest))?;
                true
            }
            None => false,
        },
        Err(_) => false,
    };
    out.push(format!(
        "token {name}: issued with {scopes}, held at {}; deliver it to its host with \
         `hgl-ai forge credential install --from - --attest {}` as the bridge's user there \
         (the token file on standard input; the command checks both before it places anything)",
        file.display(),
        attest.display()
    ));
    if !attested {
        out.push(format!(
            "token {name}: NOT attested: the forge's token table could not be read for it (needs sqlite3 and read access to the database); no host will accept it until `hgl-ai forge provision` can"
        ));
    }
    Ok(())
}

fn short_nonce() -> String {
    crate::token::generate()
        .map(|t| t.chars().take(8).collect())
        .unwrap_or_else(|_| "00000000".into())
}

/// The repository's configured code owner exists and administers it.
async fn code_owner(
    http: &dyn Http,
    dry: bool,
    admin: &str,
    owner: &str,
    repo: &str,
    code_owner: &str,
    out: &mut Vec<String>,
) -> Result<()> {
    let r = call(http, dry, Req::get(format!("/users/{code_owner}"), admin)).await?;
    if r.status == 404 {
        return Err(other(format!(
            "code owner {code_owner} is not a user of the forge; add them or change [forge_install] code_owner"
        )));
    }
    if !r.ok() {
        return Err(refused(&format!("GET /users/{code_owner}"), &r));
    }
    if code_owner != owner {
        set_permission(http, dry, admin, owner, repo, code_owner, "admin").await?;
    }
    out.push(format!(
        "repo {repo}: code owner {code_owner} administers it"
    ));
    Ok(())
}

async fn set_permission(
    http: &dyn Http,
    dry: bool,
    admin: &str,
    owner: &str,
    repo: &str,
    user: &str,
    permission: &str,
) -> Result<()> {
    let path = format!("/repos/{owner}/{repo}/collaborators/{user}");
    let body = json!({ "permission": permission }).to_string();
    let r = call(http, dry, Req::with("PUT", path.clone(), admin, &body)).await?;
    if r.ok() {
        Ok(())
    } else {
        Err(refused(&format!("PUT {path}"), &r))
    }
}

#[allow(clippy::too_many_arguments)]
async fn protect(
    http: &dyn Http,
    dry: bool,
    admin: &str,
    owner: &str,
    repo: &str,
    branch: &str,
    lander: &str,
    out: &mut Vec<String>,
) -> Result<()> {
    let base = format!("/repos/{owner}/{repo}/branch_protections");
    let existing = call(http, dry, Req::get(format!("{base}/{branch}"), admin)).await?;
    // An existing rule is changed in the landing fields only: its approvals, status checks,
    // signing and file patterns are somebody's policy and stay.
    let (method, path, verb, body) = match existing.status {
        200 => (
            "PATCH",
            format!("{base}/{branch}"),
            "updated",
            landing_fields(lander).to_string(),
        ),
        404 => (
            "POST",
            base.clone(),
            "created",
            protection_body(branch, lander).to_string(),
        ),
        _ => return Err(refused(&format!("GET {base}/{branch}"), &existing)),
    };
    let r = call(http, dry, Req::with(method, path.clone(), admin, &body)).await?;
    if !r.ok() {
        return Err(refused(&format!("{method} {path}"), &r));
    }
    out.push(format!(
        "repo {repo}: {branch} protection {verb}: only {lander} pushes or merges"
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::forge::api::fake::{Scripted, reply};
    use crate::sys::{Output, fake::Fake};

    fn forge(dir: &std::path::Path) -> ForgeInstall {
        let f: ForgeInstall = toml::from_str(&format!(
            r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
url = "https://forge.example"
owner = "fleet"
repos = ["one", "gone"]
binary = "/usr/local/bin/forgejo"
[server]
listen = "127.0.0.1:3000"
run_user = "forgejo"
data_dir = "{d}"
download_base = "https://dl.example/dl"
releases_url = "https://dl.example/releases"
admin_token_file = "{d}/admin.token"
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
            d = dir.display()
        ))
        .unwrap();
        f.validate().unwrap();
        f
    }

    fn fake_with_admin(dir: &std::path::Path) -> Fake {
        let sys = Fake::new(dir, crate::Os::Linux);
        sys.write(&dir.join("admin.token"), b"admintoken\n", 0o600)
            .unwrap();
        sys.on(|c| {
            if c.line().contains("generate-access-token") {
                Output::success("freshtoken\n")
            } else {
                Output::success("")
            }
        });
        sys
    }

    /// A forge with no users yet and one repository, `one`.
    fn empty_forge() -> Scripted {
        let made = Mutex::new(false);
        Scripted::new(move |r| {
            let path = match &r.target {
                crate::forge::api::Target::Api(p) => p.clone(),
                _ => unreachable!(),
            };
            match (r.method, path.as_str()) {
                ("GET", p) if p.starts_with("/users/") => {
                    reply(if *made.lock().unwrap() { 200 } else { 404 }, "{}")
                }
                ("GET", "/repos/fleet/one") => reply(200, "{}"),
                ("GET", "/repos/fleet/gone") => reply(404, "{}"),
                ("PUT", _) => reply(204, ""),
                ("GET", p) if p.contains("branch_protections") => reply(404, "{}"),
                ("POST", p) if p.ends_with("branch_protections") => reply(201, "{}"),
                other => panic!("unscripted {other:?}"),
            }
        })
    }

    #[tokio::test]
    async fn a_fresh_forge_gets_users_tokens_permissions_and_protection() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = fake_with_admin(dir.path());
        let http = empty_forge();
        let lines = provision(&sys, &f, &http).await.unwrap();
        let text = lines.join("\n");
        assert!(text.contains("user lander (lander): created"), "{text}");
        assert!(text.contains("repo gone: absent; skipped"), "{text}");
        assert!(text.contains("only lander pushes or merges"), "{text}");
        assert!(!text.contains("freshtoken"), "a token is never reported");
        // The bridge token is a file of mode 0600 with the role's scopes asked for.
        let token = dir.path().join("tokens/bridge-a");
        assert_eq!(sys.read_to_string(&token).unwrap().trim(), "freshtoken");
        assert_eq!(sys.mode(&token).unwrap(), 0o600);
        let runs = sys.runs().join("\n");
        assert!(
            runs.contains("--username bridge-a --token-name hgl-ai-"),
            "{runs}"
        );
        assert!(
            runs.contains("--scopes read:user,write:repository,write:issue --raw"),
            "{runs}"
        );
        assert!(
            runs.contains("--scopes read:user,read:repository,read:issue --raw"),
            "{runs}"
        );
        // Permissions: the builder reads, the writers write.
        let seen = http.seen.lock().unwrap();
        let put = |u: &str| {
            seen.iter()
                .find(|r| format!("{r:?}").contains(&format!("collaborators/{u}")))
                .and_then(|r| r.body.clone())
                .unwrap()
        };
        assert_eq!(put("builder-a"), r#"{"permission":"read"}"#);
        assert_eq!(put("bridge-a"), r#"{"permission":"write"}"#);
        // The protection names the lander alone.
        let prot = seen
            .iter()
            .find(|r| r.method == "POST" && format!("{r:?}").contains("branch_protections"))
            .and_then(|r| r.body.clone())
            .unwrap();
        let v: serde_json::Value = serde_json::from_str(&prot).unwrap();
        assert_eq!(v["push_whitelist_usernames"], json!(["lander"]));
        assert_eq!(v["merge_whitelist_usernames"], json!(["lander"]));
        assert_eq!(v["apply_to_admins"], json!(true));
        assert!(
            !seen
                .iter()
                .any(|r| r.token.as_deref() != Some("admintoken")),
            "provisioning acts as the owner's token only"
        );
    }

    #[tokio::test]
    async fn a_second_run_keeps_tokens_and_makes_no_user() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = fake_with_admin(dir.path());
        provision(&sys, &f, &empty_forge()).await.unwrap();
        let before = sys.runs().len();
        // Now every user exists and the protection does too.
        let http = Scripted::new(|r| match (r.method, format!("{r:?}")) {
            ("GET", p) if p.contains("/users/") => reply(200, "{}"),
            ("GET", p) if p.contains("branch_protections/main") => reply(200, "{}"),
            ("GET", p) if p.contains("/repos/fleet/one") => reply(200, "{}"),
            ("GET", _) => reply(404, "{}"),
            ("PUT", _) => reply(204, ""),
            ("PATCH", _) => reply(200, "{}"),
            other => panic!("unscripted {other:?}"),
        });
        let lines = provision(&sys, &f, &http).await.unwrap();
        assert_eq!(sys.runs().len(), before, "no command ran: {:?}", sys.runs());
        let text = lines.join("\n");
        assert!(text.contains("protection updated"), "{text}");
        assert!(text.contains("user bridge-a (bridge): present"), "{text}");
    }

    #[tokio::test]
    async fn an_existing_protection_is_changed_in_the_landing_fields_only() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = fake_with_admin(dir.path());
        provision(&sys, &f, &empty_forge()).await.unwrap();
        // A correctly restricted repository: approvals, status checks and signing are set.
        let http = Scripted::new(|r| match (r.method, format!("{r:?}")) {
            ("GET", p) if p.contains("/users/") => reply(200, "{}"),
            ("GET", p) if p.contains("branch_protections/main") => reply(
                200,
                r#"{"required_approvals":2,"enable_status_check":true,"require_signed_commits":true,
                    "push_whitelist_usernames":["lander","someone"],"apply_to_admins":false}"#,
            ),
            ("GET", p) if p.contains("/repos/fleet/one") => reply(200, "{}"),
            ("GET", _) => reply(404, "{}"),
            ("PUT", _) => reply(204, ""),
            ("PATCH", _) => reply(200, "{}"),
            other => panic!("unscripted {other:?}"),
        });
        provision(&sys, &f, &http).await.unwrap();
        let seen = http.seen.lock().unwrap();
        let patch = seen.iter().find(|r| r.method == "PATCH").unwrap();
        let v: serde_json::Value = serde_json::from_str(patch.body.as_deref().unwrap()).unwrap();
        let mut keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut owned: Vec<String> = landing_fields("lander")
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        owned.sort_unstable();
        assert_eq!(keys, owned.iter().map(String::as_str).collect::<Vec<_>>());
        for kept in [
            "required_approvals",
            "enable_status_check",
            "require_signed_commits",
        ] {
            assert!(
                v.get(kept).is_none(),
                "{kept} is somebody's policy and is not sent"
            );
        }
        assert_eq!(v["push_whitelist_usernames"], json!(["lander"]));
        assert_eq!(v["apply_to_admins"], json!(true));
    }

    #[tokio::test]
    async fn a_new_rule_asks_for_nothing_beyond_the_landing_fields() {
        let b = protection_body("main", "lander");
        for not in [
            "required_approvals",
            "enable_status_check",
            "require_signed_commits",
        ] {
            assert!(b.get(not).is_none(), "{not}");
        }
        assert_eq!(b["rule_name"], json!("main"));
    }

    #[tokio::test]
    async fn the_code_owner_must_exist_and_gets_admin_on_each_repository() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = forge(dir.path());
        f.code_owner = Some("codeowner".into());
        let sys = fake_with_admin(dir.path());
        let http = Scripted::new(|r| match (r.method, format!("{r:?}")) {
            ("GET", p) if p.contains("/users/") => reply(200, "{}"),
            ("GET", p) if p.contains("branch_protections") => reply(404, "{}"),
            ("GET", p) if p.contains("/repos/fleet/one") => reply(200, "{}"),
            ("GET", _) => reply(404, "{}"),
            ("PUT", _) => reply(204, ""),
            ("POST", _) => reply(201, "{}"),
            other => panic!("unscripted {other:?}"),
        });
        let lines = provision(&sys, &f, &http).await.unwrap().join("\n");
        assert!(
            lines.contains("code owner codeowner administers it"),
            "{lines}"
        );
        {
            let seen = http.seen.lock().unwrap();
            let put = seen
                .iter()
                .find(|r| r.method == "PUT" && format!("{r:?}").contains("collaborators/codeowner"))
                .unwrap();
            assert_eq!(put.body.as_deref(), Some(r#"{"permission":"admin"}"#));
        }
        // A code owner the forge does not know stops the run with a clear message.
        let missing = Scripted::new(|r| match (r.method, format!("{r:?}")) {
            ("GET", p) if p.contains("/users/codeowner") => reply(404, "{}"),
            ("GET", p) if p.contains("/users/") => reply(200, "{}"),
            ("GET", p) if p.contains("/repos/fleet/one") => reply(200, "{}"),
            ("GET", _) => reply(404, "{}"),
            ("PUT", _) => reply(204, ""),
            other => panic!("unscripted {other:?}"),
        });
        let e = provision(&sys, &f, &missing).await.unwrap_err().to_string();
        assert!(e.contains("code owner codeowner is not a user"), "{e}");
    }

    #[tokio::test]
    async fn a_run_stopped_after_the_user_was_made_finishes_on_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        sys.write(&dir.path().join("admin.token"), b"admintoken\n", 0o600)
            .unwrap();
        // The forge's command makes users but fails to make a token.
        sys.on(|c| {
            if c.line().contains("generate-access-token") {
                Output::failure(1, "disk full")
            } else {
                Output::success("")
            }
        });
        provision(&sys, &f, &empty_forge()).await.unwrap_err();
        assert_eq!(
            sys.runs()
                .iter()
                .filter(|r| r.contains("user create"))
                .count(),
            1
        );
        // The next run finds the user and finishes the token.
        sys.on(|c| {
            if c.line().contains("generate-access-token") {
                Output::success("freshtoken\n")
            } else {
                Output::success("")
            }
        });
        let http = Scripted::new(|r| match (r.method, format!("{r:?}")) {
            ("GET", p) if p.contains("/users/") => reply(200, "{}"),
            ("GET", p) if p.contains("/repos/fleet/one") && !p.contains("protect") => {
                reply(200, "{}")
            }
            ("GET", _) => reply(404, "{}"),
            ("PUT", _) => reply(204, ""),
            ("POST", _) => reply(201, "{}"),
            other => panic!("unscripted {other:?}"),
        });
        provision(&sys, &f, &http).await.unwrap();
        assert_eq!(
            sys.runs()
                .iter()
                .filter(|r| r.contains("user create"))
                .count(),
            1,
            "no second user"
        );
        for u in ["lander", "bridge-a", "builder-a"] {
            assert!(dir.path().join("tokens").join(u).exists(), "{u}");
        }
    }

    #[tokio::test]
    async fn a_dry_run_reads_the_forge_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = fake_with_admin(dir.path());
        let dry = crate::sys::DryRun::new(&sys);
        let http = empty_forge();
        let lines = provision(&dry, &f, &http).await.unwrap();
        assert!(
            lines.iter().any(|l| l.contains("would be issued")),
            "{lines:?}"
        );
        assert!(
            http.seen.lock().unwrap().iter().all(|r| r.method == "GET"),
            "a dry run sends no write"
        );
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
        assert!(!dir.path().join("tokens").exists());
        assert!(!dir.path().join("provision.lock").exists());
    }

    #[tokio::test]
    async fn a_refusal_stops_with_the_status_and_not_the_reply() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = fake_with_admin(dir.path());
        let http = Scripted::new(|_| reply(500, "secret-detail"));
        let e = provision(&sys, &f, &http).await.unwrap_err().to_string();
        assert!(e.contains("500"), "{e}");
        assert!(
            !e.contains("secret-detail") && !e.contains("admintoken"),
            "{e}"
        );
    }

    #[tokio::test]
    async fn output_that_is_not_a_token_is_not_stored() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        sys.write(&dir.path().join("admin.token"), b"admintoken\n", 0o600)
            .unwrap();
        sys.on(|_| Output::success("Error: not a token at all\n"));
        let e = provision(&sys, &f, &empty_forge())
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("not a token"), "{e}");
        assert!(!dir.path().join("tokens/lander").exists());
    }

    #[tokio::test]
    async fn two_provisions_cannot_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = fake_with_admin(dir.path());
        // Another holder has the lock.
        let held = sys
            .lock_exclusive(&dir.path().join("provision.lock"))
            .unwrap();
        let e = provision(&sys, &f, &empty_forge())
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("another"), "{e}");
        // Once it lets go, the next run takes it.
        drop(held);
        provision(&sys, &f, &empty_forge()).await.unwrap();
    }

    #[test]
    fn the_protection_whitelists_one_user_for_pushes_and_merges() {
        let b = protection_body("main", "lander");
        assert_eq!(b["enable_push_whitelist"], json!(true));
        assert_eq!(b["push_whitelist_usernames"], json!(["lander"]));
        assert_eq!(b["push_whitelist_teams"], json!([]));
        assert_eq!(b["merge_whitelist_usernames"], json!(["lander"]));
        assert_eq!(b["apply_to_admins"], json!(true));
    }

    #[tokio::test]
    async fn an_issued_token_is_attested_with_the_scopes_the_forge_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = Fake::new(dir.path(), crate::Os::Linux);
        sys.write(&dir.path().join("admin.token"), b"admintoken\n", 0o600)
            .unwrap();
        sys.write(
            &dir.path().join("custom/conf/app.ini"),
            b"[database]\nDB_TYPE = sqlite3\nPATH = data/forge.db\n",
            0o640,
        )
        .unwrap();
        // The forge's table has each token under the name it was asked for, with its scopes.
        let issued = std::cell::RefCell::new(Vec::<String>::new());
        sys.on(move |c| {
            let line = c.line();
            if line.contains("generate-access-token") {
                let w: Vec<&str> = line.split_whitespace().collect();
                let at = |k: &str| w[w.iter().position(|x| *x == k).unwrap() + 1].to_string();
                issued.borrow_mut().push(format!(
                    "{}\u{1f}{}\u{1f}{}",
                    at("--username"),
                    at("--token-name"),
                    at("--scopes")
                ));
                Output::success("freshtoken\n")
            } else if c.program == "sqlite3" {
                Output::success(format!("{}\n", issued.borrow().join("\n")))
            } else {
                Output::success("")
            }
        });
        let lines = provision(&sys, &f, &empty_forge())
            .await
            .unwrap()
            .join("\n");
        assert!(!lines.contains("NOT attested"), "{lines}");
        let file = dir.path().join("tokens/bridge-a");
        let text = sys
            .read_to_string(&crate::forge::attest::beside(&file))
            .unwrap();
        let scopes =
            crate::forge::attest::verify(&text, "freshtoken", "bridge-a", ForgeRole::Bridge)
                .unwrap();
        assert_eq!(scopes, vec!["read:user", "write:repository", "write:issue"]);
        assert!(
            !text.contains("freshtoken"),
            "the attestation holds no token"
        );
        assert!(lines.contains("--attest"), "{lines}");
    }

    #[tokio::test]
    async fn a_token_the_forges_table_cannot_vouch_for_is_said_to_be_unattested() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        // No app.ini and no sqlite3: the table cannot be read.
        let sys = fake_with_admin(dir.path());
        let lines = provision(&sys, &f, &empty_forge())
            .await
            .unwrap()
            .join("\n");
        assert!(lines.contains("token bridge-a: NOT attested"), "{lines}");
        assert!(!dir.path().join("tokens/bridge-a.attest").exists());
    }
}
