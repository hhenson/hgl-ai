//! Read-only checks for the service. ExecStartPre has no running PID or new
//! heartbeat yet. Neither path runs the general doctor's mutation probes.
use super::{Check, PROBE};
use crate::forge::{
    api::{Client, Req},
    probe,
    provision::{configured_fields, protection_differences, push_names},
};
use crate::system::{LANDER_CONFIG, LANDER_UNIT};
use crate::users::Role;
use crate::{Cmd, System};
use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, StateEntry, upgrade::BUILD_COMMIT};
use hgl_ai_config::{Config, ForgeInstall, ForgeProtection, ForgeRole};
use hgl_ai_forge::{Settings, forge};
use hgl_ai_proto::{LANDER_HEARTBEAT, land_lock_key};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

mod hub;
pub use hub::LandingHub;

const GUIDE: &str = "see docs/install-profiles.md#lander-service";

fn fail(name: impl Into<String>, reason: &str) -> Check {
    Check::fail(name, reason, GUIDE)
}

pub async fn released(s: &Settings, repo: &str, bus: &Bus) -> Check {
    let name = "lander lease";
    // A free lease is insufficient if a remaining source can land this wrapper.
    if let Err(c) = scope(s) {
        return c;
    }
    if hgl_ai_proto::repo_key(repo) != repo
        || !s.repos.iter().any(|r| r == repo)
        || s.gates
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

fn gate_digest(s: &Settings) -> Option<String> {
    serde_json::to_vec(&s.gates)
        .ok()
        .map(|bytes| hex::encode(Sha256::digest(bytes)))
}

fn scope(s: &Settings) -> Result<Vec<&str>, Check> {
    for (repo, gate) in &s.gates {
        if gate.lander_serves && !s.repos.contains(repo) {
            return Err(fail(
                format!("lander runner {repo}"),
                "missing from github.repos",
            ));
        }
    }
    s.lander_repos()
        .map_err(|e| fail("lander runner", &e.to_string()))
}

fn served(s: &Settings) -> Result<Vec<&str>, Check> {
    let repos = scope(s)?;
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

/// Before the first switch (hgl-ai#2371): check `repo` as the switch would leave it,
/// served with train and coordinator landing off. Reads only; the configuration is
/// unchanged. Refused once any repository is switched on: that is no longer the first
/// switch, and the plain preflight checks what is served.
fn candidate(s: &mut Settings, repo: &str) -> Result<Check, Check> {
    let name = format!("lander candidate {repo}");
    if let Some(on) = s
        .gates
        .iter()
        .find(|(_, g)| g.lander_serves)
        .map(|(r, _)| r)
    {
        return Err(fail(
            name,
            &format!(
                "{on} is already switched on; the candidate check is for the first switch only"
            ),
        ));
    }
    if !s.repos.iter().any(|r| r == repo) {
        return Err(fail(name, "list the repository in github.repos first"));
    }
    let Some(gate) = s.gates.get_mut(repo) else {
        return Err(fail(
            name,
            "give the repository an explicit gate table first",
        ));
    };
    let also = match (gate.train, gate.coordinator_lands) {
        (false, false) => "",
        (true, false) => "; the switch must also turn train off",
        (false, true) => "; the switch must also turn coordinator_lands off",
        (true, true) => "; the switch must also turn train and coordinator_lands off",
    };
    gate.lander_serves = true;
    gate.train = false;
    gate.coordinator_lands = false;
    // The switched configuration must pass the same gate rules a load applies.
    hgl_ai_config::github::validate_gates(&s.gates, &s.spec_repos)
        .map_err(|e| fail(name.clone(), &format!("the switch would be refused: {e}")))?;
    Ok(Check::ok(
        name,
        format!("switched off, checked as served{also}"),
    ))
}

pub async fn checks(
    sys: &dyn System,
    cfg: &Config,
    mode: &str,
    candidate_repo: Option<&str>,
) -> Vec<Check> {
    let Ok(mut s) = Settings::from_config(cfg) else {
        return vec![fail("lander settings", "invalid landing settings")];
    };
    let mut out = Vec::new();
    if let Some(repo) = candidate_repo {
        if mode != "preflight" {
            return vec![fail("lander candidate", "only with --landing preflight")];
        }
        match candidate(&mut s, repo) {
            Ok(c) => out.push(c),
            Err(c) => return vec![c],
        }
    }
    let repos = match served(&s) {
        Ok(repos) => repos,
        Err(c) => return vec![c],
    };
    let Some(commit) = BUILD_COMMIT else {
        return vec![fail("lander binary", "missing build commit")];
    };
    out.push(Check::ok("lander binary", commit));
    let mut targets = BTreeMap::new();
    for repo in &repos {
        let resolved = s.resolved_repo(repo);
        if s.github_serves(repo) {
            return vec![fail(format!("lander runner {repo}"), "requires Forgejo")];
        }
        // Identify the checked route across roles without printing private URLs.
        let route = resolved.landing_route();
        targets.insert((*repo).to_owned(), route.clone());
        out.push(Check::ok(
            format!("lander runner {repo}"),
            format!("train and coordinator_lands off, target {route}"),
        ));
    }
    if matches!(mode, "preflight" | "protection") {
        let Some(digest) = gate_digest(&s) else {
            return vec![fail("lander gate digest", "cannot digest gate tables")];
        };
        out.push(Check::ok("lander gate digest", digest));
    }
    if mode == "protection" {
        out.extend(protections(sys, cfg, &s, &repos).await);
        return out;
    }
    let coord = mode == Role::Coord.as_str();
    let role = if coord { Role::Coord } else { Role::Lander };
    let hub = match LandingHub::open(sys, cfg, role).await {
        Ok(hub) => hub,
        Err(c) => return vec![c],
    };
    if !coord {
        out.extend(forge_checks(cfg, &s, &repos).await);
    }
    let unit = if mode == Role::Lander.as_str() {
        let Some(unit) = active_unit(sys) else {
            out.push(fail(
                "lander unit",
                "inactive, unreadable or wrong service user",
            ));
            return out;
        };
        out.push(Check::ok(
            "lander unit",
            format!("active pid {} invocation {}", unit.pid, unit.invocation),
        ));
        Some(unit)
    } else {
        None
    };
    let Ok(entry) = hub.bus.state_get(LANDER_HEARTBEAT).await else {
        out.push(fail("lander hub", "cannot read heartbeat key"));
        return out;
    };
    out.push(hub.confirm().await);
    let now = Utc::now();
    let preflight = mode == "preflight";
    out.push(publication(hub.state(), entry.as_ref(), now, preflight));
    if !preflight {
        let beat = entry.and_then(|e| serde_json::from_str(&e.value).ok());
        out.extend(heartbeat(beat, now, commit, unit.as_ref(), &s, &targets));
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

#[derive(Debug, PartialEq, Eq)]
struct Unit {
    pid: u32,
    invocation: String,
}

fn valid_invocation(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit()) && id.bytes().any(|c| c != b'0')
}

fn active_unit(sys: &dyn System) -> Option<Unit> {
    let o = sys
        .query(
            &Cmd::new("systemctl")
                .args([
                    "show",
                    "-p",
                    "ActiveState,User,MainPID,InvocationID",
                    LANDER_UNIT,
                ])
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
    let pid = field("MainPID=")?.parse().ok().filter(|pid| *pid > 1)?;
    let invocation = field("InvocationID=")?.to_owned();
    valid_invocation(&invocation).then_some(Unit { pid, invocation })
}

#[derive(Deserialize)]
struct Heartbeat {
    process: u32,
    invocation: String,
    targets: BTreeMap<String, String>,
    mirrors: BTreeMap<String, String>,
    running_commit: String,
    last_round: DateTime<Utc>,
    errors: Vec<String>,
    gate_digest: String,
}

fn heartbeat(
    beat: Option<Heartbeat>,
    now: DateTime<Utc>,
    commit: &str,
    unit: Option<&Unit>,
    s: &Settings,
    targets: &BTreeMap<String, String>,
) -> Vec<Check> {
    let name = "lander heartbeat";
    let Some(b) = beat else {
        return vec![fail(name, "absent or invalid heartbeat")];
    };
    let health = if !fresh(now, b.last_round) {
        fail(name, "stale or future last_round")
    } else if !b.errors.is_empty() {
        fail(name, "service reported errors")
    } else if b.targets != *targets {
        fail(name, "service destinations or served repositories differ")
    } else if b.mirrors.keys().ne(targets.keys())
        || (unit.is_some()
            && b.mirrors
                .iter()
                .any(|(repo, loaded)| s.landing_mirror_digest(repo).as_ref() != Some(loaded)))
    {
        // Only the installed lander probes the mirror. The coordinator need
        // not have access to the staging configuration or its credentials.
        fail(
            name,
            "service staging mirrors differ from the probed routes",
        )
    } else if b.process <= 1
        || !valid_invocation(&b.invocation)
        || unit.is_some_and(|u| b.process != u.pid || b.invocation != u.invocation)
        || b.running_commit != commit
    {
        fail(name, "wrong service invocation, process or running commit")
    } else {
        Check::ok(
            name,
            format!(
                "{} pid {} invocation {}",
                b.last_round, b.process, b.invocation
            ),
        )
    };
    let gates = match gate_digest(s) {
        Some(local) if local == b.gate_digest => Check::ok("lander gate digest", local),
        _ => fail(
            "lander gate digest",
            "gate tables differ or cannot be serialized",
        ),
    };
    vec![health, gates]
}

async fn mirror(repo: &str, url: Option<&str>) -> Check {
    use forge::git::{GitEndpoint, GitWorkspace};
    let name = format!("lander mirror {repo}");
    let Some(url) = url.filter(|url| probe::host_port(url).is_some()) else {
        return fail(name, "missing remote staging mirror");
    };
    // Match Remotes::mirror, including the isolated Git configuration.
    if let Ok(ws) = GitWorkspace::new().await
        && let Ok(Some(sha)) = ws
            .remote_ref(&GitEndpoint::unauthenticated(url), "refs/heads/main")
            .await
    {
        Check::ok(name, sha)
    } else {
        fail(name, "cannot read mirror main as lander")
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
        && resolved.repo == repo
        && resolved.owner == f.owner()
        && resolved.api_base.trim_end_matches('/') == http.base()
        && resolved.clone_url == f.clone_url(repo)
}

// A clone template and the installation inventory can both be derived
// from the same stale profile. Ask the protected API for its Git endpoint.
async fn push_target(http: &Client, target: &forge::ResolvedRepo, token: &str) -> Check {
    let name = format!("lander Git target {}", target.repo);
    let full = format!("{}/{}", target.owner, target.repo);
    if let Some(metadata) = get(http, &format!("/repos/{full}"), token).await
        && metadata["full_name"] == full
        && metadata["clone_url"] == target.clone_url
        && hgl_ai_config::forge_install::plain_url(&target.clone_url)
        && let Some(id) = metadata["id"].as_u64().filter(|id| *id > 0)
    {
        Check::ok(
            name,
            format!("repository {id} target {}", target.landing_route()),
        )
    } else {
        fail(
            name,
            "cannot bind Git push URL to protected Forgejo repository",
        )
    }
}

/// Check the actual in-memory settings in land serve too. ExecStartPre
/// and ExecStart load their configuration independently.
pub async fn service_target(cfg: &Config, s: &Settings, repo: &str) -> Check {
    if let Ok(Some(f)) = cfg.resolve_forge_install()
        && let Ok(http) = Client::for_install(&f)
        && installed(s, &f, &http, repo)
        && let Ok(read) = forge::read_token(s, repo)
    {
        return push_target(&http, &s.resolved_repo(repo), &read).await;
    }
    fail(
        format!("lander Git target {repo}"),
        "cannot verify installed Forgejo profile",
    )
}

async fn forge_checks(cfg: &Config, s: &Settings, repos: &[&str]) -> Vec<Check> {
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
        out.push(mirror(repo, s.landing_mirror(repo)).await);
        let read = forge::read_token(s, repo).ok().filter(|t| *t != token);
        if let Some(read) = &read {
            out.push(push_target(&http, &s.resolved_repo(repo), read).await);
        }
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
        out.push(push_target(&http, &s.resolved_repo(repo), &admin).await);
        let extra = push_users(cfg, repo);
        out.push(protection(&http, f.owner(), repo, &admin, user, extra).await);
    }
    out
}

/// The configured users who may push `main` of `repo` beside the lander.
fn push_users<'a>(cfg: &'a Config, repo: &str) -> &'a [String] {
    cfg.forge
        .as_ref()
        .and_then(|f| f.repositories.get(repo))
        .map_or(&[], |r| &r.protection.push_users)
}

async fn protection(
    http: &Client,
    owner: &str,
    repo: &str,
    admin: &str,
    user: &str,
    extra: &[String],
) -> Check {
    let name = format!("lander protection {repo}");
    let path = format!("/repos/{owner}/{repo}/branch_protections/main");
    let Some(rule) = get(http, &path, admin).await else {
        return fail(name, "cannot read main protection");
    };
    // Of the configuration only the extra push users count here: merges are the lander's.
    let expected = configured_fields(
        user,
        &ForgeProtection {
            push_users: extra.to_vec(),
            ..Default::default()
        },
    );
    let pushes = push_names(user, extra).join(", ");
    if protection_differences(&rule, &expected).is_some_and(|d| d.is_empty()) {
        Check::ok(
            name,
            format!("only {pushes} may push, only {user} may merge, admins bound"),
        )
    } else {
        fail(
            name,
            &format!(
                "require push by {pushes} only, merge by {user} only, no teams or deploy keys, admins bound"
            ),
        )
    }
}

#[cfg(test)]
mod tests;
