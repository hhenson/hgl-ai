//! `doctor` on the forge (FORGE-3, FORGE-4): the service answers, it is not behind the LTS
//! line's latest, `main` is protected for the lander alone, and each token has its row's
//! rights and no others. Reads and refused probes only: nothing is changed.

use hgl_ai_config::{Forge, ForgeRole, parse_version};
use serde_json::Value;

use super::Check;
use crate::forge::api::{Http, Req};
use crate::forge::rights::{PROBES, Seen, classify, compare, row};
use crate::forge::{admin_token, latest_of_line, read_token, token_path, version_text};
use crate::sys::System;

/// A string the forge sent, bounded for a report line.
fn short(s: &str) -> String {
    s.chars().take(40).collect()
}

/// Every forge check this host can make: the hub's (with the owner's token) and its own
/// token's.
pub async fn checks(sys: &dyn System, f: &Forge, http: &dyn Http) -> Vec<Check> {
    let mut out = Vec::new();
    if f.server.is_some() {
        hub_checks(sys, f, http, &mut out).await;
    }
    if let Some(c) = &f.credential {
        let path = sys.env().expand(&c.file);
        out.push(match read_token(sys, &path) {
            Ok(t) => token_check(http, f, &c.user, c.role, &t).await,
            Err(e) => Check::fail(
                format!("forge token {}", c.user),
                e.to_string(),
                format!("put the token of {} in {}, mode 0600", c.user, c.file),
            ),
        });
    }
    out
}

async fn hub_checks(sys: &dyn System, f: &Forge, http: &dyn Http, out: &mut Vec<Check>) {
    let Some(s) = &f.server else { return };
    let admin = match admin_token(sys, f) {
        Ok(t) => t,
        Err(e) => {
            out.push(Check::fail(
                "forge service",
                e.to_string(),
                "`hgl-ai forge install` makes the owner's token",
            ));
            return;
        }
    };
    let name = &f.product;
    let version = match http.send(Req::get("/version", &admin)).await {
        Ok(r) if r.ok() => r
            .json()
            .and_then(|v| v["version"].as_str().map(str::to_string)),
        Ok(r) => {
            out.push(Check::fail(
                "forge service",
                format!("{name} answers {} to the owner's token", r.status),
                "check the owner's token file, or the service's `journalctl`",
            ));
            return;
        }
        Err(e) => {
            out.push(Check::fail(
                "forge service",
                format!("{name} does not answer: {e}"),
                format!("`systemctl status {name}`; `hgl-ai forge install` if it is not installed"),
            ));
            return;
        }
    };
    let Some(running) = version.as_deref().and_then(parse_version) else {
        out.push(Check::fail(
            "forge service",
            format!("{name} answers, but its version is unreadable"),
            "check the service's version endpoint",
        ));
        return;
    };
    out.push(Check::ok(
        "forge service",
        format!("{name} {} answers", version_text(running)),
    ));
    out.push(version_check(http, f, &s.releases_url, running).await);
    for repo in &f.repos {
        out.push(protection_check(http, f, &admin, repo).await);
    }
    for u in &f.users {
        out.push(user_check(http, f, &admin, &u.name, u.role).await);
        let path = token_path(s, &u.name);
        let path = sys.env().expand(&path.display().to_string());
        if sys.exists(&path) {
            out.push(match read_token(sys, &path) {
                Ok(t) => token_check(http, f, &u.name, u.role, &t).await,
                Err(e) => Check::fail(
                    format!("forge token {}", u.name),
                    e.to_string(),
                    format!("`chmod 600 {}`", path.display()),
                ),
            });
        } else {
            out.push(Check::warn(
                format!("forge token {}", u.name),
                "no token issued yet",
                "`hgl-ai forge provision`",
            ));
        }
    }
}

async fn version_check(
    http: &dyn Http,
    f: &Forge,
    releases_url: &str,
    running: (u32, u32, u32),
) -> Check {
    let line = &f.lts_line;
    if running.0.to_string() != *line {
        return Check::fail(
            "forge version",
            format!("{} is not on the LTS line {line}", version_text(running)),
            "`hgl-ai forge upgrade` within the line; a new line is the owner's decision",
        );
    }
    let latest = match http.send(Req::anonymous(releases_url)).await {
        Ok(r) if r.ok() => latest_of_line(&r.body, line),
        _ => None,
    };
    match latest {
        Some(l) if running < l => Check::fail(
            "forge version",
            format!(
                "{} is behind the LTS line's latest {}",
                version_text(running),
                version_text(l)
            ),
            format!("`hgl-ai forge upgrade --to {}`", version_text(l)),
        ),
        Some(l) => Check::ok(
            "forge version",
            format!(
                "{} is the latest of line {line} ({})",
                version_text(running),
                version_text(l)
            ),
        ),
        None => Check::warn(
            "forge version",
            format!(
                "cannot read the LTS line's latest from releases_url; running {}",
                version_text(running)
            ),
            "check [forge.server] releases_url and the host's outbound access",
        ),
    }
}

/// What is wrong with a branch protection record: it must let only `lander` push and merge,
/// and bind administrators.
pub fn protection_problems(v: &Value, lander: &str) -> Vec<String> {
    let names = |key: &str| -> Option<Vec<String>> {
        Some(
            v.get(key)?
                .as_array()?
                .iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect(),
        )
    };
    let flag = |key: &str| v[key].as_bool();
    let mut p = Vec::new();
    let only_lander = |key: &str| names(key).as_deref() == Some(&[lander.to_string()][..]);
    let empty = |key: &str| names(key).is_none_or(|n| n.is_empty());
    if flag("enable_push") != Some(true) || flag("enable_push_whitelist") != Some(true) {
        p.push("pushes are not limited to a whitelist".to_string());
    }
    if !only_lander("push_whitelist_usernames") {
        p.push(format!("the push whitelist is not {lander} alone"));
    }
    if !empty("push_whitelist_teams") || flag("push_whitelist_deploy_keys") == Some(true) {
        p.push("a team or a deploy key may push".to_string());
    }
    if flag("enable_merge_whitelist") != Some(true) || !only_lander("merge_whitelist_usernames") {
        p.push(format!("the merge whitelist is not {lander} alone"));
    }
    if !empty("merge_whitelist_teams") {
        p.push("a team may merge".to_string());
    }
    if flag("apply_to_admins") != Some(true) {
        p.push("administrators are not bound".to_string());
    }
    p
}

async fn protection_check(http: &dyn Http, f: &Forge, admin: &str, repo: &str) -> Check {
    let name = format!("forge protection {repo}");
    let Some(lander) = f.lander() else {
        return Check::fail(
            name,
            "no lander user is configured",
            "add a [[forge.user]] with role lander",
        );
    };
    let path = format!(
        "/repos/{}/{repo}/branch_protections/{}",
        f.owner, f.main_branch
    );
    match http.send(Req::get(path, admin)).await {
        Ok(r) if r.ok() => {
            let problems = r.json().map_or_else(
                || vec!["unreadable".to_string()],
                |v| protection_problems(&v, lander),
            );
            if problems.is_empty() {
                Check::ok(
                    name,
                    format!(
                        "{} moves only by {lander}; administrators are bound",
                        f.main_branch
                    ),
                )
            } else {
                Check::fail(name, problems.join("; "), "`hgl-ai forge provision`")
            }
        }
        Ok(r) if r.status == 404 => Check::fail(
            name,
            format!(
                "{} has no protection (or the repository is absent)",
                f.main_branch
            ),
            "`hgl-ai forge provision` (the import makes the repository)",
        ),
        Ok(r) => Check::fail(
            name,
            format!("the forge answered {}", r.status),
            "check the owner's token",
        ),
        Err(e) => Check::fail(name, e, "check the forge service"),
    }
}

/// The user exists, is an administrator only when its row says so, and holds its row's
/// permission on each repository.
async fn user_check(http: &dyn Http, f: &Forge, admin: &str, user: &str, role: ForgeRole) -> Check {
    let name = format!("forge user {user}");
    let reply = match http.send(Req::get(format!("/users/{user}"), admin)).await {
        Ok(r) if r.ok() => r,
        Ok(r) if r.status == 404 => {
            return Check::fail(name, "absent", "`hgl-ai forge provision`");
        }
        Ok(r) => {
            return Check::fail(
                name,
                format!("the forge answered {}", r.status),
                "check the owner's token",
            );
        }
        Err(e) => return Check::fail(name, e, "check the forge service"),
    };
    let want = row(role);
    let mut problems = Vec::new();
    let is_admin = reply
        .json()
        .and_then(|v| v["is_admin"].as_bool())
        .unwrap_or(false);
    if is_admin != want.admin {
        problems.push(if is_admin {
            "is an administrator".to_string()
        } else {
            "is not an administrator".to_string()
        });
    }
    if let Some(perm) = want.permission {
        for repo in &f.repos {
            let path = format!("/repos/{}/{repo}/collaborators/{user}/permission", f.owner);
            match http.send(Req::get(path, admin)).await {
                Ok(r) if r.ok() => {
                    let got = r
                        .json()
                        .and_then(|v| v["permission"].as_str().map(str::to_string))
                        .unwrap_or_default();
                    if got != perm {
                        problems.push(format!(
                            "{repo}: permission {:?}, row says {perm}",
                            short(&got)
                        ));
                    }
                }
                // The repository is not there yet; its protection check says so.
                Ok(r) if r.status == 404 => {}
                Ok(r) => problems.push(format!("{repo}: the forge answered {}", r.status)),
                Err(e) => problems.push(format!("{repo}: {e}")),
            }
        }
    }
    if problems.is_empty() {
        Check::ok(
            name,
            match want.permission {
                Some(p) => format!("{role}: {p} on {} repositories", f.repos.len()),
                None => format!("{role}"),
            },
        )
    } else {
        Check::fail(name, problems.join("; "), "`hgl-ai forge provision`")
    }
}

/// One token: it belongs to `user`, and the probes show its row's rights and no others.
async fn token_check(
    http: &dyn Http,
    f: &Forge,
    user: &str,
    role: ForgeRole,
    token: &str,
) -> Check {
    let name = format!("forge token {user}");
    let reissue = format!("issue {user} a new token with `hgl-ai forge provision`");
    let who = match http.send(Req::get("/user", token)).await {
        Ok(r) if r.ok() => r.json(),
        Ok(r) if matches!(r.status, 401 | 403) => {
            return Check::fail(
                name,
                format!("the forge refuses the token ({})", r.status),
                reissue,
            );
        }
        Ok(r) => {
            return Check::fail(
                name,
                format!("the forge answered {}", r.status),
                "check the forge service",
            );
        }
        Err(e) => return Check::fail(name, e, "check the forge service"),
    };
    let login = who
        .as_ref()
        .and_then(|v| v["login"].as_str())
        .unwrap_or_default();
    if login != user {
        return Check::fail(
            name,
            format!("the token belongs to {:?}, not {user}", short(login)),
            reissue,
        );
    }
    let is_admin = who
        .as_ref()
        .and_then(|v| v["is_admin"].as_bool())
        .unwrap_or(false);
    if is_admin != row(role).admin {
        return Check::fail(
            name,
            if is_admin {
                format!("{user} is an administrator; its row ({role}) is not")
            } else {
                format!("{user} is not an administrator; its row ({role}) is")
            },
            "`hgl-ai forge provision`",
        );
    }
    let Some(repo) = f.repos.first() else {
        return Check::fail(name, "no repository to probe", "set [forge] repos");
    };
    let mut seen = Vec::new();
    for p in PROBES {
        let req = Req {
            method: p.method,
            target: crate::forge::api::Target::Api(p.path_for(&f.owner, repo)),
            token: Some(token.to_string()),
            body: p.body.map(str::to_string),
        };
        let s = match http.send(req).await {
            Ok(r) => classify(p, r.status),
            Err(_) => Seen::Unclear,
        };
        seen.push((*p, s));
    }
    let drift = compare(role, &seen);
    if drift.is_clean() {
        return Check::ok(
            name,
            format!("{role}: {} and no more", row(role).scopes.join(", ")),
        );
    }
    let mut parts = Vec::new();
    if !drift.extra.is_empty() {
        parts.push(format!(
            "rights outside its row ({role}): {}",
            drift.extra.join("; ")
        ));
    }
    if !drift.missing.is_empty() {
        parts.push(format!(
            "lacks rights of its row: {}",
            drift.missing.join("; ")
        ));
    }
    if !drift.unclear.is_empty() {
        parts.push(format!("no clear answer to {}", drift.unclear.join("; ")));
    }
    Check::fail(name, parts.join("; "), reissue)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;
    use crate::doctor::Level;
    use crate::forge::api::{
        Target,
        fake::{Scripted, reply},
    };
    use crate::forge::provision::protection_body;
    use crate::sys::fake::Fake;

    fn forge(dir: &std::path::Path) -> Forge {
        let f: Forge = toml::from_str(&format!(
            r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
url = "https://forge.example"
owner = "fleet"
repos = ["one"]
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

    /// A forge as installed: the grants of each user's token follow its row, except where
    /// `tweak` changes the status of a probe for one token.
    struct World {
        version: &'static str,
        latest: &'static str,
        protection: Value,
        /// (token, scope) pairs whose probe is answered against the row.
        flip: Mutex<Vec<(&'static str, &'static str)>>,
        owner_of: fn(&str) -> (&'static str, ForgeRole),
    }

    fn owner_of(token: &str) -> (&'static str, ForgeRole) {
        match token {
            "tlander" => ("lander", ForgeRole::Lander),
            "tbridge" => ("bridge-a", ForgeRole::Bridge),
            "tbuilder" => ("builder-a", ForgeRole::Builder),
            _ => ("nobody", ForgeRole::Builder),
        }
    }

    fn world() -> World {
        World {
            version: "15.0.12+gitea-1.22.0",
            latest: "v15.0.12",
            protection: protection_body("main", "lander"),
            flip: Mutex::new(Vec::new()),
            owner_of,
        }
    }

    impl World {
        fn http(self) -> Scripted {
            Scripted::new(move |r| {
                let path = match &r.target {
                    Target::Api(p) => p.clone(),
                    Target::Absolute(_) => {
                        return reply(
                            200,
                            &format!(
                                r#"[{{"tag_name":"{}"}},{{"tag_name":"v17.0.2"}}]"#,
                                self.latest
                            ),
                        );
                    }
                };
                let token = r.token.as_deref().unwrap_or_default();
                if token == "admintoken" {
                    return match path.as_str() {
                        "/version" => reply(200, &json!({"version": self.version}).to_string()),
                        p if p.starts_with("/users/") => reply(200, r#"{"is_admin":false}"#),
                        p if p.contains("/collaborators/builder-a/permission") => {
                            reply(200, r#"{"permission":"read"}"#)
                        }
                        p if p.contains("/permission") => reply(200, r#"{"permission":"write"}"#),
                        p if p.contains("branch_protections") => {
                            reply(200, &self.protection.to_string())
                        }
                        other => panic!("unscripted {other}"),
                    };
                }
                let (login, role) = (self.owner_of)(token);
                if path == "/user" {
                    return reply(200, &json!({"login": login, "is_admin": false}).to_string());
                }
                let probe = PROBES
                    .iter()
                    .find(|p| p.method == r.method && p.path_for("fleet", "one") == path)
                    .unwrap_or_else(|| panic!("unscripted probe {path}"));
                let mut granted = row(role).grants(probe.scope);
                if self
                    .flip
                    .lock()
                    .unwrap()
                    .contains(&(token_name(token), probe.scope))
                {
                    granted = !granted;
                }
                reply(
                    if !granted {
                        403
                    } else if probe.is_write() {
                        422
                    } else {
                        200
                    },
                    "{}",
                )
            })
        }
    }

    fn token_name(t: &str) -> &'static str {
        match t {
            "tlander" => "tlander",
            "tbridge" => "tbridge",
            _ => "tbuilder",
        }
    }

    fn setup(dir: &std::path::Path) -> Fake {
        let sys = Fake::new(dir, crate::Os::Linux);
        for (file, token) in [
            ("admin.token", "admintoken"),
            ("tokens/lander", "tlander"),
            ("tokens/bridge-a", "tbridge"),
            ("tokens/builder-a", "tbuilder"),
        ] {
            sys.write(&dir.join(file), format!("{token}\n").as_bytes(), 0o600)
                .unwrap();
        }
        sys
    }

    fn by_name<'a>(checks: &'a [Check], name: &str) -> &'a Check {
        checks.iter().find(|c| c.name == name).unwrap_or_else(|| {
            panic!(
                "{name} in {:?}",
                checks.iter().map(|c| &c.name).collect::<Vec<_>>()
            )
        })
    }

    #[tokio::test]
    async fn a_forge_as_installed_passes_every_check() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let out = checks(&sys, &forge(dir.path()), &world().http()).await;
        let bad: Vec<_> = out.iter().filter(|c| c.level != Level::Ok).collect();
        assert!(bad.is_empty(), "{bad:#?}");
        assert!(by_name(&out, "forge service").detail.contains("15.0.12"));
        assert!(
            by_name(&out, "forge protection one")
                .detail
                .contains("lander")
        );
    }

    #[tokio::test]
    async fn a_version_behind_the_lts_latest_fails() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let mut w = world();
        w.version = "15.0.11+gitea-1.22.0";
        let out = checks(&sys, &forge(dir.path()), &w.http()).await;
        let c = by_name(&out, "forge version");
        assert_eq!(c.level, Level::Fail);
        assert!(c.detail.contains("behind"), "{c:?}");
        assert!(c.fix.as_deref().unwrap().contains("--to 15.0.12"));
    }

    #[tokio::test]
    async fn another_line_than_the_configured_fails_and_a_silent_listing_warns() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let mut w = world();
        w.version = "17.0.2";
        let out = checks(&sys, &forge(dir.path()), &w.http()).await;
        assert!(
            by_name(&out, "forge version")
                .detail
                .contains("not on the LTS line")
        );
        let down = Scripted::new(|r| match &r.target {
            Target::Absolute(_) => Err("connection failed".into()),
            Target::Api(p) if p == "/version" => reply(200, r#"{"version":"15.0.12"}"#),
            _ => reply(500, ""),
        });
        let out = checks(&sys, &forge(dir.path()), &down).await;
        assert_eq!(by_name(&out, "forge version").level, Level::Warn);
    }

    #[tokio::test]
    async fn a_service_that_does_not_answer_is_one_failure_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let down = Scripted::new(|_| Err("connection failed".into()));
        let out = checks(&sys, &forge(dir.path()), &down).await;
        assert_eq!(out.len(), 1, "{out:#?}");
        assert_eq!(out[0].level, Level::Fail);
        assert!(out[0].detail.contains("does not answer"));
    }

    #[tokio::test]
    async fn a_token_with_a_right_outside_its_row_fails() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        // The builder's token can write issues.
        let w = world();
        w.flip.lock().unwrap().push(("tbuilder", "write:issue"));
        let out = checks(&sys, &forge(dir.path()), &w.http()).await;
        let c = by_name(&out, "forge token builder-a");
        assert_eq!(c.level, Level::Fail);
        assert!(c.detail.contains("outside its row (builder)"), "{c:?}");
        assert!(c.detail.contains("write:issue"), "{c:?}");
        // The others are untouched.
        assert_eq!(by_name(&out, "forge token bridge-a").level, Level::Ok);
    }

    #[tokio::test]
    async fn a_token_lacking_a_right_of_its_row_and_a_foreign_token_fail() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let w = world();
        w.flip.lock().unwrap().push(("tbridge", "write:repository"));
        let out = checks(&sys, &forge(dir.path()), &w.http()).await;
        let c = by_name(&out, "forge token bridge-a");
        assert!(c.detail.contains("lacks rights of its row"), "{c:?}");
        // lander's file holds the bridge's token.
        sys.write(&dir.path().join("tokens/lander"), b"tbridge\n", 0o600)
            .unwrap();
        let out = checks(&sys, &forge(dir.path()), &world().http()).await;
        let c = by_name(&out, "forge token lander");
        assert_eq!(c.level, Level::Fail);
        assert!(c.detail.contains("belongs to \"bridge-a\""), "{c:?}");
    }

    #[tokio::test]
    async fn a_probe_the_forge_accepts_is_reported_as_a_possible_change() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let http = Scripted::new(|r| {
            let t = r.token.as_deref().unwrap_or_default();
            if t == "admintoken" {
                return match &r.target {
                    Target::Api(p) if p == "/version" => reply(200, r#"{"version":"15.0.12"}"#),
                    Target::Api(p) if p.starts_with("/users/") => {
                        reply(200, r#"{"is_admin":false}"#)
                    }
                    Target::Api(p) if p.contains("permission") => {
                        reply(200, r#"{"permission":"read"}"#)
                    }
                    Target::Api(p) if p.contains("branch_protections") => {
                        reply(200, &protection_body("main", "lander").to_string())
                    }
                    Target::Absolute(_) => reply(200, r#"[{"tag_name":"v15.0.12"}]"#),
                    _ => reply(404, ""),
                };
            }
            match &r.target {
                Target::Api(p) if p == "/user" => {
                    reply(200, r#"{"login":"builder-a","is_admin":false}"#)
                }
                _ if r.method == "POST" => reply(201, "{}"),
                _ => reply(200, "{}"),
            }
        });
        let mut f = forge(dir.path());
        f.users
            .retain(|u| u.name == "lander" || u.name == "builder-a");
        let out = checks(&sys, &f, &http).await;
        let c = by_name(&out, "forge token builder-a");
        assert_eq!(c.level, Level::Fail);
        assert!(c.detail.contains("may have changed state"), "{c:?}");
    }

    #[tokio::test]
    async fn the_owners_token_is_never_the_probe_and_no_token_leaks_into_a_line() {
        let dir = tempfile::tempdir().unwrap();
        let sys = setup(dir.path());
        let http = world().http();
        let out = checks(&sys, &forge(dir.path()), &http).await;
        let lines: Vec<String> = out.iter().map(Check::line).collect();
        for l in &lines {
            assert!(!l.contains("admintoken") && !l.contains("tbuilder"), "{l}");
        }
        let probes = http
            .seen
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.method == "POST")
            .count();
        assert!(probes > 0);
        assert!(
            http.seen
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.method == "POST")
                .all(
                    |r| r.token.as_deref() != Some("admintoken") && r.body.as_deref() == Some("{}")
                ),
            "the probes are empty-bodied and not the owner's"
        );
    }

    #[test]
    fn protection_must_name_the_lander_alone_and_bind_administrators() {
        let good = protection_body("main", "lander");
        assert!(protection_problems(&good, "lander").is_empty());
        for (key, bad) in [
            ("push_whitelist_usernames", json!(["lander", "bridge-a"])),
            ("merge_whitelist_usernames", json!([])),
            ("push_whitelist_teams", json!(["owners"])),
            ("enable_push_whitelist", json!(false)),
            ("apply_to_admins", json!(false)),
            ("push_whitelist_deploy_keys", json!(true)),
            ("enable_merge_whitelist", json!(false)),
        ] {
            let mut v = good.clone();
            v[key] = bad;
            assert!(!protection_problems(&v, "lander").is_empty(), "{key}");
        }
        assert!(!protection_problems(&json!({}), "lander").is_empty());
    }
}
