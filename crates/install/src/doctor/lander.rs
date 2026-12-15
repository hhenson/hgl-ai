//! Read-only checks for the service. ExecStartPre has no running PID or new
//! heartbeat yet. Neither path runs the general doctor's mutation probes.
use super::{Check, PROBE};
use crate::forge::{
    api::{Client, Req},
    probe,
};
use crate::system::{LANDER_CONFIG, LANDER_UNIT};
use crate::users::Role;
use crate::{Cmd, System};
use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, StateEntry, upgrade::BUILD_COMMIT};
use hgl_ai_config::{Config, ForgeInstall, ForgeRole};
use hgl_ai_forge::{Settings, forge};
use hgl_ai_proto::{LANDER_HEARTBEAT, land_lock_key};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;

const GUIDE: &str = "see docs/install-profiles.md#lander-service";

fn fail(name: impl Into<String>, reason: &str) -> Check {
    Check::fail(name, reason, GUIDE)
}

pub async fn released(cfg: &Config, repo: &str, bus: &Bus) -> Check {
    let name = "lander lease";
    if !cfg.github.repos.iter().any(|r| r == repo)
        || cfg
            .github
            .gate
            .get(repo)
            .is_some_and(|g| g.lander_serves || g.train || g.coordinator_lands)
    {
        return fail(
            name,
            "list the repository and switch off every runner first",
        );
    }
    let key = land_lock_key(repo);
    lease_check(
        &key,
        bus.lock_get(&key).await.ok().map(|entry| entry.is_some()),
    )
}

fn lease_check(key: &str, held: Option<bool>) -> Check {
    let name = "lander lease";
    match held {
        Some(false) => Check::ok(name, format!("{key} absent")),
        Some(true) => fail(name, "lease still held"),
        None => fail(name, "cannot verify lease release"),
    }
}

fn gate_digest(cfg: &Config) -> Option<String> {
    // L1 hashes the full ordered Settings::gates cloned from github.gate.
    serde_json::to_vec(&cfg.github.gate)
        .ok()
        .map(|bytes| hex::encode(Sha256::digest(bytes)))
}

fn served(cfg: &Config) -> Result<Vec<&str>, Check> {
    let mut repos = Vec::new();
    for (repo, gate) in &cfg.github.gate {
        if gate.lander_serves {
            if !cfg.github.repos.contains(repo) || gate.train || gate.coordinator_lands {
                return Err(fail(
                    format!("lander runner {repo}"),
                    "require github.repos membership, train and coordinator_lands off",
                ));
            }
            repos.push(repo.as_str());
        }
    }
    if repos.is_empty() {
        return Err(fail("lander runner", "no served repositories"));
    }
    Ok(repos)
}

pub fn modes() -> [&'static str; 4] {
    [
        "preflight",
        Role::Lander.as_str(),
        Role::Coord.as_str(),
        "protection",
    ]
}

pub async fn checks(sys: &dyn System, cfg: &Config, mode: &str) -> Vec<Check> {
    let repos = match served(cfg) {
        Ok(repos) => repos,
        Err(c) => return vec![c],
    };
    let Ok(s) = Settings::from_config(cfg) else {
        return vec![fail("lander settings", "invalid landing settings")];
    };
    let Some(commit) = BUILD_COMMIT else {
        return vec![fail("lander binary", "missing build commit")];
    };
    let mut out = vec![Check::ok("lander binary", commit)];
    for repo in &repos {
        let resolved = s.resolved_repo(repo);
        if s.github_serves(repo) {
            return vec![fail(format!("lander runner {repo}"), "requires Forgejo")];
        }
        // Identify the checked route across roles without printing private URLs.
        let route = hex::encode(Sha256::digest(format!(
            "{}/{}/{repo}",
            resolved.api_base, resolved.owner
        )));
        out.push(Check::ok(
            format!("lander runner {repo}"),
            format!("train and coordinator_lands off, target {route}"),
        ));
    }
    if matches!(mode, "preflight" | "protection") {
        let Some(digest) = gate_digest(cfg) else {
            return vec![fail("lander gate digest", "cannot digest gate tables")];
        };
        out.push(Check::ok("lander gate digest", digest));
    }
    if mode == "protection" {
        out.extend(protections(sys, cfg, &s, &repos).await);
        return out;
    }
    let coord = mode == Role::Coord.as_str();
    let role = if coord { Role::Coord } else { Role::Lander }.as_str();
    if !coord {
        let env = sys.env();
        if env.config_path != Path::new(LANDER_CONFIG)
            || env.credential_override.is_some()
            || cfg.github.landing_via_sudo
            || !sys
                .query(&Cmd::new("id").arg("-un").timeout(PROBE))
                .is_ok_and(|o| o.ok() && o.stdout.trim() == env.install.lander_user)
        {
            return vec![fail(
                "lander identity",
                "run as the installed lander with its fixed configuration and no credential override",
            )];
        }
        out.extend(forge_checks(sys, cfg, &s, &repos).await);
    }
    let pid = if mode == Role::Lander.as_str() {
        let Some(pid) = active_pid(sys) else {
            out.push(fail(
                "lander unit",
                "inactive, unreadable or wrong service user",
            ));
            return out;
        };
        out.push(Check::ok("lander unit", format!("active pid {pid}")));
        Some(pid)
    } else {
        None
    };
    if !cfg
        .token_file()
        .is_ok_and(|path| sys.mode(&path).is_ok_and(crate::token::mode_ok))
    {
        out.push(fail("lander hub", "require a private role credential"));
        return out;
    }
    let Ok(bus) = Bus::connect(cfg).await else {
        out.push(fail("lander hub", "cannot connect"));
        return out;
    };
    if bus.credential_role() != Some(role) {
        out.push(fail("lander hub", "wrong hub credential role"));
        return out;
    }
    let Ok(store) = bus.state_identity().await else {
        out.push(fail("lander hub", "cannot identify heartbeat store"));
        return out;
    };
    let Ok(entry) = bus.state_get(LANDER_HEARTBEAT).await else {
        out.push(fail("lander hub", "cannot read heartbeat key"));
        return out;
    };
    if !matches!(bus.state_identity().await, Ok(current) if current == store) {
        out.push(fail(
            "lander hub",
            "cannot confirm the same heartbeat store",
        ));
        return out;
    }
    out.push(Check::ok(
        "lander hub",
        format!("{role} can read heartbeat key"),
    ));
    let now = Utc::now();
    let preflight = mode == "preflight";
    out.push(publication(store, entry.as_ref(), now, preflight));
    if !preflight {
        let beat = entry.and_then(|e| serde_json::from_str(&e.value).ok());
        out.extend(heartbeat(beat, now, commit, pid, cfg));
    }
    out
}

fn fresh(now: DateTime<Utc>, at: DateTime<Utc>) -> bool {
    (chrono::Duration::zero()..=chrono::Duration::minutes(2)).contains(&(now - at))
}

// The hub's write time and revision identify the observation. A process
// timestamp alone cannot prove that two roles checked the same publication.
fn publication(
    store: i128,
    entry: Option<&StateEntry>,
    now: DateTime<Utc>,
    preflight: bool,
) -> Check {
    let name = "lander heartbeat publication";
    let Some(entry) = entry else {
        return if preflight {
            Check::ok(name, format!("store {store} absent heartbeat"))
        } else {
            fail(name, "no publication")
        };
    };
    let Ok(nanos) = i64::try_from(entry.created_nanos) else {
        return fail(name, "invalid publication time");
    };
    let written = DateTime::from_timestamp_nanos(nanos);
    if !preflight && !fresh(now, written) {
        return fail(name, "stale or future publication");
    }
    Check::ok(
        name,
        format!("store {store} revision {} at {written}", entry.revision),
    )
}

fn active_pid(sys: &dyn System) -> Option<u32> {
    let o = sys
        .query(
            &Cmd::new("systemctl")
                .args(["show", "-p", "ActiveState,User,MainPID", LANDER_UNIT])
                .timeout(PROBE),
        )
        .ok()?;
    let field = |key: &str| o.stdout.lines().find_map(|line| line.strip_prefix(key));
    if !o.ok()
        || field("ActiveState=")? != "active"
        || field("User=")? != sys.env().install.lander_user
    {
        return None;
    }
    field("MainPID=")?.parse().ok().filter(|pid| *pid > 1)
}

#[derive(Deserialize)]
struct Heartbeat {
    process: u32,
    running_commit: String,
    last_round: DateTime<Utc>,
    errors: Vec<String>,
    gate_digest: String,
}

fn heartbeat(
    beat: Option<Heartbeat>,
    now: DateTime<Utc>,
    commit: &str,
    pid: Option<u32>,
    cfg: &Config,
) -> Vec<Check> {
    let name = "lander heartbeat";
    let Some(b) = beat else {
        return vec![fail(name, "absent or invalid heartbeat")];
    };
    let health = if !fresh(now, b.last_round) {
        fail(name, "stale or future last_round")
    } else if !b.errors.is_empty() {
        fail(name, "service reported errors")
    } else if b.process <= 1 || pid.is_some_and(|p| b.process != p) || b.running_commit != commit {
        fail(name, "wrong process or running commit")
    } else {
        Check::ok(name, format!("{} pid {}", b.last_round, b.process))
    };
    let gates = match gate_digest(cfg) {
        Some(local) if local == b.gate_digest => Check::ok("lander gate digest", local),
        _ => fail(
            "lander gate digest",
            "gate tables differ or cannot be serialized",
        ),
    };
    vec![health, gates]
}

fn mirror(sys: &dyn System, repo: &str, url: Option<&str>) -> Check {
    let name = format!("lander mirror {repo}");
    let Some(url) = url.filter(|url| probe::host_port(url).is_some()) else {
        return fail(name, "missing remote staging mirror");
    };
    // A local insteadOf rewrite could otherwise pass with a local clone.
    let effective = Cmd::unattended("git")
        .args(["ls-remote", "--get-url", "--", url])
        .bounded_output(4096)
        .timeout(PROBE);
    if !sys
        .query(&effective)
        .is_ok_and(|o| o.ok() && !o.stdout_invalid && o.stdout.trim() == url)
    {
        return fail(name, "cannot confirm configured mirror destination");
    }
    let reference = "refs/heads/main";
    let cmd = Cmd::unattended("git")
        .args(["ls-remote", "--exit-code", "--", url, reference])
        .env("GIT_TERMINAL_PROMPT", "0")
        .bounded_output(4096)
        .timeout(PROBE);
    let head = sys
        .query(&cmd)
        .ok()
        .filter(|o| o.ok() && !o.stdout_invalid)
        .and_then(|o| {
            hgl_ai_forge::forge::git::parse_ls_remote_head(&o.stdout, reference)
                .ok()
                .flatten()
        });
    match head {
        Some(sha) => Check::ok(name, sha),
        None => fail(name, "cannot read mirror main as lander"),
    }
}

async fn get(http: &Client, path: &str, token: &str) -> Option<Value> {
    http.send(Req::get(path, token))
        .await
        .ok()
        .filter(|r| r.ok())?
        .json()
}

fn installed(s: &Settings, f: &ForgeInstall, http: &Client, repo: &str) -> bool {
    let resolved = s.resolved_repo(repo);
    f.main_branch == "main"
        && f.repos.iter().any(|r| r == repo)
        && resolved.owner == f.owner()
        && resolved.api_base.trim_end_matches('/') == http.base()
}

async fn forge_checks(sys: &dyn System, cfg: &Config, s: &Settings, repos: &[&str]) -> Vec<Check> {
    let name = "lander forge";
    let Ok(Some(f)) = cfg.resolve_forge_install() else {
        return vec![fail(name, "missing or invalid forge_install")];
    };
    let Some(cred) = f
        .credential
        .as_ref()
        .filter(|c| c.role == ForgeRole::Lander)
    else {
        return vec![fail(name, "missing installed lander credential")];
    };
    if f.lander().is_some_and(|user| user != cred.user) {
        return vec![fail(name, "wrong lander identity")];
    }
    let Ok(http) = Client::for_install(&f) else {
        return vec![fail(name, "cannot open forge client")];
    };
    if let Some(repo) = repos.iter().find(|repo| !installed(s, &f, &http, repo)) {
        return vec![fail(
            format!("{name} {repo}"),
            "repository outside installed Forgejo profile",
        )];
    }
    let Ok(token) = forge::github::read_role_token(Path::new(&cred.file)) else {
        return vec![fail(name, "cannot read private lander token")];
    };
    let Some(who) = get(&http, "/user", &token).await else {
        return vec![fail(name, "cannot verify lander token")];
    };
    if who["login"] != cred.user || who["is_admin"] != false {
        return vec![fail(name, "expected the configured non-admin lander")];
    }
    let mut out = vec![Check::ok(name, format!("non-admin lander {}", cred.user))];
    for &repo in repos {
        out.push(mirror(sys, repo, s.landing_mirror(repo)));
        let read = forge::read_token(s, repo).ok().filter(|t| *t != token);
        out.push(profile(&http, f.owner(), repo, read.as_deref(), &cred.user).await);
    }
    out
}

async fn profile(http: &Client, owner: &str, repo: &str, read: Option<&str>, user: &str) -> Check {
    let name = format!("lander profile {repo}");
    if let Some(read) = read
        && let Some(who) = get(http, "/user", read).await
        && who["login"]
            .as_str()
            .is_some_and(|login| !login.is_empty() && !login.eq_ignore_ascii_case(user))
        && who["is_admin"] == false
        && let Some(branch) = get(http, &format!("/repos/{owner}/{repo}/branches/main"), read).await
        && let Some(sha) = branch["commit"]["id"].as_str()
        && hgl_ai_proto::check_head(sha).is_ok()
    {
        Check::ok(name, sha)
    } else {
        fail(name, "distinct non-admin profile token must read main")
    }
}

// The installed Forgejo lander has no permission to read branch protections.
// Run this part separately under the forge administrator's existing profile.
async fn protections(sys: &dyn System, cfg: &Config, s: &Settings, repos: &[&str]) -> Vec<Check> {
    let name = "lander protection";
    let Ok(Some(f)) = cfg.resolve_forge_install() else {
        return vec![fail(name, "missing or invalid forge_install")];
    };
    let (Some(user), Ok(http), Ok(admin)) = (
        f.lander(),
        Client::for_install(&f),
        crate::forge::admin_token(sys, &f),
    ) else {
        return vec![fail(
            name,
            "require installed forge administrator and lander inventory",
        )];
    };
    let mut out = Vec::new();
    for &repo in repos {
        if !installed(s, &f, &http, repo) {
            out.push(fail(
                format!("{name} {repo}"),
                "repository outside installed Forgejo profile",
            ));
            continue;
        }
        out.push(protection(&http, f.owner(), repo, &admin, user).await);
    }
    out
}

async fn protection(http: &Client, owner: &str, repo: &str, admin: &str, user: &str) -> Check {
    let name = format!("lander protection {repo}");
    let path = format!("/repos/{owner}/{repo}/branch_protections/main");
    let Some(rule) = get(http, &path, admin).await else {
        return fail(name, "cannot read main protection");
    };
    let expected = crate::forge::provision::landing_fields(user);
    if expected.as_object().is_some_and(|fields| {
        fields
            .iter()
            .all(|(key, wanted)| rule.get(key) == Some(wanted))
    }) {
        Check::ok(
            name,
            format!("only {user} may push and merge, admins bound"),
        )
    } else {
        fail(
            name,
            "require lander-only push and merge, no teams or deploy keys, admins bound",
        )
    }
}

#[cfg(test)]
mod tests;
