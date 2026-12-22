//! `hgl-ai forge provision`: repositories, teams, labels, users, their tokens and permissions,
//! and the protection of the main branch, made to match `[forge]` (FORGE-4). Every step looks
//! first and acts only when the forge differs, so a run stopped anywhere is finished by
//! the next, and two runs cannot overlap (a lock in the data directory).

use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_config::{
    Forge, ForgeInstall, ForgeLabel, ForgeProtection, ForgeRepository, ForgeRole, ForgeServer,
    ForgeTeam, ForgeTeamPermission,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::api::{Client, Reply, Req};
use super::rights::row;
use super::{admin_token, product_cmd, token_from_output, token_path};
use crate::sys::System;
use crate::{Error, Result, io_at, other, run_ok};

/// The part of a branch protection this install owns: pushes and merges are whitelisted to
/// `lander` alone, no team and no deploy key, and administrators are bound, so the owner's
/// token is off the landing path. An existing rule is changed in these fields only. The
/// configuration may add names to the pushes of one repository ([`configured_fields`]).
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
    named(branch, landing_fields(lander))
}

/// `fields` as a new rule for `branch`.
fn named(branch: &str, mut v: Value) -> Value {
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
async fn call(http: &Client, dry: bool, req: Req) -> Result<Reply> {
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Postcondition {
    Repository { repo: String },
    Teams,
    RepositoryTeams { repo: String },
    Labels { repo: String },
    User { user: String },
    Token { user: String },
    CodeOwner { repo: String },
    Protection { repo: String },
}

pub(crate) trait ChangeObserver {
    fn intend(&mut self, line: &str, postcondition: &Postcondition) -> Result<()>;
    fn complete(&mut self, line: &str) -> Result<()>;
}

#[derive(Default)]
struct Log<'a> {
    lines: Vec<String>,
    changes: Vec<String>,
    observer: Option<&'a mut dyn ChangeObserver>,
}

impl Log<'_> {
    fn status(&mut self, line: String) {
        self.lines.push(line);
    }

    fn intend(&mut self, line: &str, postcondition: &Postcondition) -> Result<()> {
        if let Some(observer) = self.observer.as_deref_mut() {
            observer.intend(line, postcondition)?;
        }
        Ok(())
    }

    fn change(&mut self, line: &str) -> Result<()> {
        if let Some(observer) = self.observer.as_deref_mut() {
            observer.complete(line)?;
        }
        self.lines.push(line.to_string());
        self.changes.push(line.to_string());
        Ok(())
    }
}

pub(crate) struct Report {
    pub lines: Vec<String>,
    pub changes: Vec<String>,
}

pub(crate) struct Failure {
    pub error: Box<Error>,
    pub report: Report,
}

/// Provision the legacy `[forge_install]` inventory.
pub async fn provision(sys: &dyn System, f: &ForgeInstall, http: &Client) -> Result<Vec<String>> {
    provision_report(sys, f, None, http)
        .await
        .map(|r| r.lines)
        .map_err(|f| *f.error)
}

/// Provision an installation together with its declarative `[forge]` inventory.
pub async fn provision_with_inventory(
    sys: &dyn System,
    f: &ForgeInstall,
    inventory: &Forge,
    http: &Client,
) -> Result<Vec<String>> {
    provision_report(sys, f, Some(inventory), http)
        .await
        .map(|r| r.lines)
        .map_err(|f| *f.error)
}

pub(crate) async fn provision_report(
    sys: &dyn System,
    f: &ForgeInstall,
    inventory: Option<&Forge>,
    http: &Client,
) -> std::result::Result<Report, Failure> {
    provision_report_inner(sys, f, inventory, http, None).await
}

pub(crate) async fn provision_report_observed(
    sys: &dyn System,
    f: &ForgeInstall,
    inventory: Option<&Forge>,
    http: &Client,
    observer: &mut dyn ChangeObserver,
) -> std::result::Result<Report, Failure> {
    provision_report_inner(sys, f, inventory, http, Some(observer)).await
}

async fn provision_report_inner(
    sys: &dyn System,
    f: &ForgeInstall,
    inventory: Option<&Forge>,
    http: &Client,
    observer: Option<&mut dyn ChangeObserver>,
) -> std::result::Result<Report, Failure> {
    let mut log = Log {
        observer,
        ..Log::default()
    };
    let result = provision_inner(sys, f, inventory, http, &mut log).await;
    let report = Report {
        lines: log.lines,
        changes: log.changes,
    };
    match result {
        Ok(()) => Ok(report),
        Err(error) => Err(Failure {
            error: Box::new(error),
            report,
        }),
    }
}

/// Provision the forge. The lines say what was found and what changed; never a token.
async fn provision_inner(
    sys: &dyn System,
    f: &ForgeInstall,
    inventory: Option<&Forge>,
    http: &Client,
    out: &mut Log<'_>,
) -> Result<()> {
    let s = f.server.as_ref().ok_or_else(|| {
        other("no [forge.server] on this host: provision runs on the forge's host")
    })?;
    let admin = admin_token(sys, f)?;
    let lander = f
        .lander()
        .ok_or_else(|| other("[forge] has no lander user"))?;
    let dry = sys.dry_run();
    // One provision at a time; the lock goes with its holder.
    let lock_path = std::path::Path::new(&s.data_dir).join("provision.lock");
    let _lock = sys.lock_exclusive(&lock_path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::WouldBlock {
            other("another `forge provision` is running")
        } else {
            io_at(&lock_path)(e)
        }
    })?;
    let repositories = inventory.map(|i| scoped_repositories(f, i));
    let team_names = repositories.as_ref().map(team_names).unwrap_or_default();
    if !team_names.is_empty() {
        require_organization(http, dry, &admin, f.owner()).await?;
    }

    let issuer = issuer_key(sys, s)?;
    if let Some(k) = &issuer {
        out.status(format!(
            "issuer key {}: set [forge_install] attestation_key to it on each host that holds a credential",
            k.public_key()
        ));
    }
    for u in &f.users {
        ensure_user(
            sys,
            f,
            s,
            http,
            &admin,
            &u.name,
            u.role,
            issuer.as_ref(),
            out,
        )
        .await?;
    }

    let teams = match inventory {
        Some(i) if !team_names.is_empty() => {
            ensure_teams(http, dry, &admin, f.owner(), i, &team_names, out).await?
        }
        _ => BTreeMap::new(),
    };

    for repo in &f.repos {
        let configured = repositories.as_ref().and_then(|all| all.get(repo).copied());
        let path = format!("/repos/{}/{repo}", f.owner());
        let mut r = call(http, dry, Req::get(&path, &admin)).await?;
        if r.status == 404 && configured.is_some_and(|r| r.make) {
            let change = format!("repo {repo}: created");
            out.intend(&change, &Postcondition::Repository { repo: repo.clone() })?;
            create_repository(http, dry, &admin, f.owner(), repo, &f.main_branch).await?;
            out.change(&change)?;
            if dry {
                continue;
            }
            r = Reply {
                status: 200,
                body: String::new(),
            };
        }
        if r.status == 404 {
            out.status(format!(
                "repo {repo}: absent; skipped (the import makes it, then run this again)"
            ));
            continue;
        }
        if !r.ok() {
            return Err(refused(&format!("GET /repos/{}/{repo}", f.owner()), &r));
        }
        for u in &f.users {
            if let Some(perm) = row(u.role).permission {
                set_permission(
                    http,
                    dry,
                    &admin,
                    f.owner(),
                    repo,
                    &u.name,
                    perm,
                    Postcondition::User {
                        user: u.name.clone(),
                    },
                    out,
                )
                .await?;
            }
        }
        if let Some(owner) = f.code_owner.as_deref() {
            code_owner(http, dry, &admin, f.owner(), repo, owner, out).await?;
        }
        out.status(format!("repo {repo}: collaborators set"));
        if let Some(repository) = configured {
            ensure_repository_teams(http, dry, &admin, f.owner(), repo, repository, &teams, out)
                .await?;
            ensure_labels(
                http,
                dry,
                &admin,
                f.owner(),
                repo,
                repository,
                inventory.expect("a configured repository has an inventory"),
                out,
            )
            .await?;
        }
        protect(
            http,
            dry,
            &admin,
            f.owner(),
            repo,
            &f.main_branch,
            lander,
            configured.map_or(&ForgeProtection::default(), |r| &r.protection),
            out,
        )
        .await?;
    }
    Ok(())
}

/// The repositories of `inventory` this installation provisions: `[forge.repositories]`
/// narrowed to `[forge_install] repos`. The doctor checks exactly the same set.
pub(crate) fn scoped_repositories<'a>(
    f: &'a ForgeInstall,
    inventory: &'a Forge,
) -> BTreeMap<&'a String, &'a ForgeRepository> {
    inventory
        .repositories
        .iter()
        .filter(|(name, _)| f.repos.contains(*name))
        .collect()
}

/// Every team name the scoped inventory uses, for repositories and for merges. The provision
/// creates and fills exactly these teams; the doctor checks exactly these.
pub(crate) fn team_names(scoped: &BTreeMap<&String, &ForgeRepository>) -> BTreeSet<String> {
    scoped
        .values()
        .flat_map(|r| {
            r.teams
                .iter()
                .chain(r.protection.merge_teams.iter())
                .cloned()
        })
        .collect()
}

/// One repository's team attachment differences: the configured names that are not attached,
/// and the attached teams this install manages that the configuration no longer wants. A team
/// the forge attaches to every repository (`includes_all_repositories`) and a team this
/// install does not manage are left alone.
pub(crate) fn repository_team_problems(
    existing: &[Value],
    wanted: &BTreeSet<&str>,
    managed: &BTreeSet<&str>,
) -> (Vec<String>, Vec<String>) {
    let missing = wanted
        .iter()
        .filter(|name| !existing.iter().any(|v| name_matches(v, name)))
        .map(|name| name.to_string())
        .collect();
    let detached = existing
        .iter()
        .filter(|team| team["includes_all_repositories"].as_bool() != Some(true))
        .filter(|team| {
            managed.iter().any(|n| name_matches(team, n))
                && !wanted.iter().any(|n| name_matches(team, n))
        })
        .filter_map(|team| team.get("name").and_then(Value::as_str))
        .map(str::to_string)
        .collect();
    (missing, detached)
}

pub(crate) async fn list(http: &Client, dry: bool, admin: &str, path: &str) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for page in 1..=100 {
        let join = if path.contains('?') { '&' } else { '?' };
        let request = format!("{path}{join}limit=50&page={page}");
        let r = call(http, dry, Req::get(&request, admin)).await?;
        if !r.ok() {
            return Err(refused(&format!("GET {request}"), &r));
        }
        let values = r
            .json()
            .and_then(|v| v.as_array().cloned())
            .ok_or_else(|| other(format!("GET {request}: the forge's reply was not a list")))?;
        let count = values.len();
        out.extend(values);
        if count < 50 {
            return Ok(out);
        }
    }
    Err(other(format!(
        "GET {path}: more than 100 pages; the inventory is too large to reconcile safely"
    )))
}

pub(crate) async fn list_once(
    http: &Client,
    dry: bool,
    admin: &str,
    path: &str,
) -> Result<Vec<Value>> {
    let r = call(http, dry, Req::get(path, admin)).await?;
    if !r.ok() {
        return Err(refused(&format!("GET {path}"), &r));
    }
    r.json()
        .and_then(|v| v.as_array().cloned())
        .ok_or_else(|| other(format!("GET {path}: the forge's reply was not a list")))
}

pub(crate) fn id(value: &Value, what: &str) -> Result<String> {
    match value.get("id") {
        Some(Value::Number(n)) => Ok(n.to_string()),
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        _ => Err(other(format!("the forge's {what} has no usable id"))),
    }
}

fn segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub(crate) fn name_matches(value: &Value, name: &str) -> bool {
    value
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|n| n.eq_ignore_ascii_case(name))
        || value
            .get("lower_name")
            .and_then(Value::as_str)
            .is_some_and(|n| n.eq_ignore_ascii_case(name))
}

async fn require_organization(http: &Client, dry: bool, admin: &str, owner: &str) -> Result<()> {
    let path = format!("/orgs/{owner}");
    let r = call(http, dry, Req::get(&path, admin)).await?;
    match r.status {
        200 => Ok(()),
        404 => Err(other(format!(
            "forge owner {owner} is not an organization: [forge] teams and merge_teams require an existing organization; create it before `forge provision`"
        ))),
        _ => Err(refused(&format!("GET {path}"), &r)),
    }
}

async fn create_repository(
    http: &Client,
    dry: bool,
    admin: &str,
    owner: &str,
    repo: &str,
    branch: &str,
) -> Result<()> {
    let org = call(http, dry, Req::get(format!("/orgs/{owner}"), admin)).await?;
    let path = match org.status {
        200 => format!("/orgs/{owner}/repos"),
        404 => "/user/repos".to_string(),
        _ => return Err(refused(&format!("GET /orgs/{owner}"), &org)),
    };
    let body = json!({
        "name": repo,
        "private": true,
        "auto_init": true,
        "default_branch": branch,
    })
    .to_string();
    let r = call(http, dry, Req::with("POST", &path, admin, &body)).await?;
    if r.ok() {
        Ok(())
    } else {
        Err(refused(&format!("POST {path}"), &r))
    }
}

pub(crate) fn permission_name(permission: ForgeTeamPermission) -> &'static str {
    match permission {
        ForgeTeamPermission::Read => "read",
        ForgeTeamPermission::Write => "write",
        ForgeTeamPermission::Admin => "admin",
    }
}

const TEAM_UNITS: [&str; 3] = ["repo.code", "repo.issues", "repo.pulls"];

fn team_body(name: &str, permission: ForgeTeamPermission, create: bool) -> Value {
    let mut body = json!({
        "name": name,
        "permission": permission_name(permission),
    });
    if permission != ForgeTeamPermission::Admin {
        body["units"] = json!(TEAM_UNITS);
    }
    if create {
        body["includes_all_repositories"] = json!(false);
    }
    body
}

pub(crate) fn team_permission_matches(value: &Value, permission: ForgeTeamPermission) -> bool {
    let actual = value.get("permission").and_then(Value::as_str);
    actual == Some(permission_name(permission))
        || permission == ForgeTeamPermission::Admin && actual == Some("owner")
}

async fn ensure_teams(
    http: &Client,
    dry: bool,
    admin: &str,
    owner: &str,
    inventory: &Forge,
    names: &BTreeSet<String>,
    out: &mut Log<'_>,
) -> Result<BTreeMap<String, String>> {
    let base = format!("/orgs/{owner}/teams");
    let existing = list(http, dry, admin, &base).await?;
    let mut resolved = BTreeMap::new();
    for name in names {
        let team = &inventory.teams[name];
        let found = existing.iter().find(|v| name_matches(v, name));
        let remote_name = found
            .and_then(|v| v.get("name"))
            .and_then(Value::as_str)
            .unwrap_or(name)
            .to_string();
        let team_id = match found {
            Some(v) => {
                let team_id = id(v, "team")?;
                if !team_permission_matches(v, team.permission) {
                    let path = format!("/teams/{team_id}");
                    let body = team_body(name, team.permission, false).to_string();
                    let change = format!("team {name}: permission updated");
                    out.intend(&change, &Postcondition::Teams)?;
                    let r = call(http, dry, Req::with("PATCH", &path, admin, &body)).await?;
                    if !r.ok() {
                        return Err(refused(&format!("PATCH {path}"), &r));
                    }
                    out.change(&change)?;
                }
                team_id
            }
            None => {
                let body = team_body(name, team.permission, true).to_string();
                let change = format!("team {name}: created");
                out.intend(&change, &Postcondition::Teams)?;
                let r = call(http, dry, Req::with("POST", &base, admin, &body)).await?;
                if !r.ok() {
                    return Err(refused(&format!("POST {base}"), &r));
                }
                out.change(&change)?;
                if dry {
                    continue;
                }
                r.json()
                    .as_ref()
                    .ok_or_else(|| other(format!("team {name}: the create reply was unreadable")))
                    .and_then(|v| id(v, "new team"))?
            }
        };
        ensure_team_members(http, dry, admin, name, &team_id, team, out).await?;
        resolved.insert(name.clone(), remote_name);
    }
    Ok(resolved)
}

async fn ensure_team_members(
    http: &Client,
    dry: bool,
    admin: &str,
    name: &str,
    team_id: &str,
    team: &ForgeTeam,
    out: &mut Log<'_>,
) -> Result<()> {
    let base = format!("/teams/{team_id}/members");
    let existing = list(http, dry, admin, &base).await?;
    let current = existing
        .iter()
        .filter_map(|v| v.get("login").and_then(Value::as_str))
        .collect::<BTreeSet<_>>();
    let wanted = team
        .members
        .iter()
        .map(String::as_str)
        .collect::<BTreeSet<_>>();
    for member in wanted.difference(&current) {
        let path = format!("{base}/{}", segment(member));
        let change = format!("team {name}: member {member} added");
        out.intend(&change, &Postcondition::Teams)?;
        let r = call(http, dry, Req::with("PUT", &path, admin, "{}")).await?;
        if !r.ok() {
            return Err(refused(&format!("PUT {path}"), &r));
        }
        out.change(&change)?;
    }
    for member in current.difference(&wanted) {
        let path = format!("{base}/{}", segment(member));
        let change = format!("team {name}: member {member} removed");
        out.intend(&change, &Postcondition::Teams)?;
        let r = call(http, dry, Req::with("DELETE", &path, admin, "{}")).await?;
        if !r.ok() {
            return Err(refused(&format!("DELETE {path}"), &r));
        }
        out.change(&change)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn ensure_repository_teams(
    http: &Client,
    dry: bool,
    admin: &str,
    owner: &str,
    repo: &str,
    repository: &ForgeRepository,
    teams: &BTreeMap<String, String>,
    out: &mut Log<'_>,
) -> Result<()> {
    let base = format!("/repos/{owner}/{repo}/teams");
    if teams.is_empty()
        && repository.teams.is_empty()
        && repository.protection.merge_teams.is_empty()
    {
        return Ok(());
    }
    // Forgejo's repository-team list is unpaginated; adding page parameters would repeat it.
    let existing = list_once(http, dry, admin, &base).await?;
    let wanted = repository
        .teams
        .iter()
        .map(String::as_str)
        .chain(repository.protection.merge_teams.iter().map(String::as_str))
        .collect::<BTreeSet<_>>();
    let managed = teams.keys().map(String::as_str).collect::<BTreeSet<_>>();
    let (missing, detached) = repository_team_problems(&existing, &wanted, &managed);
    for name in &missing {
        let remote_name = teams.get(name).map(String::as_str).unwrap_or(name);
        let path = format!("{base}/{}", segment(remote_name));
        let change = format!("repo {repo}: team {name} added");
        out.intend(
            &change,
            &Postcondition::RepositoryTeams { repo: repo.into() },
        )?;
        let r = call(http, dry, Req::with("PUT", &path, admin, "{}")).await?;
        if !r.ok() {
            return Err(refused(&format!("PUT {path}"), &r));
        }
        out.change(&change)?;
    }
    for name in &detached {
        let path = format!("{base}/{}", segment(name));
        let change = format!("repo {repo}: team {name} removed");
        out.intend(
            &change,
            &Postcondition::RepositoryTeams { repo: repo.into() },
        )?;
        let r = call(http, dry, Req::with("DELETE", &path, admin, "{}")).await?;
        if !r.ok() {
            return Err(refused(&format!("DELETE {path}"), &r));
        }
        out.change(&change)?;
    }
    Ok(())
}

fn label_body(name: &str, label: &ForgeLabel) -> String {
    json!({
        "name": name,
        "color": label.color,
        "description": label.description,
    })
    .to_string()
}

pub(crate) fn color_eq(a: &str, b: &str) -> bool {
    a.trim_start_matches('#')
        .eq_ignore_ascii_case(b.trim_start_matches('#'))
}

#[allow(clippy::too_many_arguments)]
async fn ensure_labels(
    http: &Client,
    dry: bool,
    admin: &str,
    owner: &str,
    repo: &str,
    repository: &ForgeRepository,
    inventory: &Forge,
    out: &mut Log<'_>,
) -> Result<()> {
    let base = format!("/repos/{owner}/{repo}/labels");
    let existing = list(http, dry, admin, &base).await?;
    for name in &repository.labels {
        let label = &inventory.labels[name];
        let found = existing
            .iter()
            .find(|v| v.get("name").and_then(Value::as_str) == Some(name.as_str()));
        match found {
            Some(v)
                if v.get("color")
                    .and_then(Value::as_str)
                    .is_some_and(|c| color_eq(c, &label.color))
                    && v.get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        == label.description => {}
            Some(v) => {
                let path = format!("{base}/{}", id(v, "label")?);
                let body = label_body(name, label);
                let change = format!("repo {repo}: label {name} updated");
                out.intend(&change, &Postcondition::Labels { repo: repo.into() })?;
                let r = call(http, dry, Req::with("PATCH", &path, admin, &body)).await?;
                if !r.ok() {
                    return Err(refused(&format!("PATCH {path}"), &r));
                }
                out.change(&change)?;
            }
            None => {
                let body = label_body(name, label);
                let change = format!("repo {repo}: label {name} created");
                out.intend(&change, &Postcondition::Labels { repo: repo.into() })?;
                let r = call(http, dry, Req::with("POST", &base, admin, &body)).await?;
                if !r.ok() {
                    return Err(refused(&format!("POST {base}"), &r));
                }
                out.change(&change)?;
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn ensure_user(
    sys: &dyn System,
    f: &ForgeInstall,
    s: &ForgeServer,
    http: &Client,
    admin: &str,
    name: &str,
    role: ForgeRole,
    issuer: Option<&nkeys::KeyPair>,
    out: &mut Log<'_>,
) -> Result<()> {
    let dry = sys.dry_run();
    let r = call(http, dry, Req::get(format!("/users/{name}"), admin)).await?;
    match r.status {
        200 => out.status(format!("user {name} ({role}): present")),
        404 => {
            let change = format!("user {name} ({role}): created");
            out.intend(
                &change,
                &Postcondition::User {
                    user: name.to_string(),
                },
            )?;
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
            out.change(&change)?;
        }
        _ => return Err(refused(&format!("GET /users/{name}"), &r)),
    }
    let file = token_path(s, name);
    let file = sys.env().expand(&file.display().to_string());
    if sys.exists(&file) {
        out.status(format!("token {name}: {} present", file.display()));
        // A run stopped between the token and its attestation, or a token issued before
        // attestations existed, is finished here, by the forge's own handle for the token.
        reconcile_attestation(sys, s, name, role, &file, issuer, out)?;
        return Ok(());
    }
    // The token's name is new each time: a run stopped between the forge making the token
    // and the file holding it leaves one token nobody can read, and the next run makes
    // another.
    let token_name = format!("hgl-ai-{}", short_nonce());
    let scopes = scope_list(role);
    let change = format!(
        "token {name}: issued with {scopes}, held at {}",
        file.display()
    );
    out.intend(
        &change,
        &Postcondition::Token {
            user: name.to_string(),
        },
    )?;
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
        out.status(format!("token {name}: would be issued and written"));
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
    out.change(&change)?;
    reconcile_attestation(sys, s, name, role, &file, issuer, out)?;
    Ok(())
}

/// The issuer's signing key: made on the first provision, kept in the data directory (0600, the
/// service user's). Its public half is what hosts put in `attestation_key`.
fn issuer_key(sys: &dyn System, s: &ForgeServer) -> Result<Option<nkeys::KeyPair>> {
    if sys.dry_run() {
        return Ok(None);
    }
    let seed_file = std::path::Path::new(&s.data_dir).join("attest.seed");
    let pub_file = std::path::Path::new(&s.data_dir).join("attest.pub");
    if sys.exists(&seed_file) {
        let seed = sys.read_to_string(&seed_file).map_err(io_at(&seed_file))?;
        let key = nkeys::KeyPair::from_seed(seed.trim())
            .map_err(|_| other(format!("{} is not an issuer seed", seed_file.display())))?;
        // A run stopped after the seed and before its public half leaves the seed alone: the
        // public file is made from it now (and mended if it says something else).
        let public = format!("{}\n", key.public_key());
        if sys.read_to_string(&pub_file).ok().as_deref() != Some(public.as_str()) {
            sys.write(&pub_file, public.as_bytes(), 0o644)
                .map_err(io_at(&pub_file))?;
        }
        return Ok(Some(key));
    }
    let key = nkeys::KeyPair::new_user();
    let seed = key
        .seed()
        .map_err(|_| other("the issuer key has no seed"))?;
    sys.write(&seed_file, format!("{seed}\n").as_bytes(), 0o600)
        .map_err(io_at(&seed_file))?;
    sys.write(
        &pub_file,
        format!("{}\n", key.public_key()).as_bytes(),
        0o644,
    )
    .map_err(io_at(&pub_file))?;
    Ok(Some(key))
}

/// Make `<token file>.attest` hold the forge's record of the token, signed. An attestation that
/// already verifies is kept. The row is found by the token's last eight characters, which the
/// forge keeps for each token, so a token whose attestation was never written (a run stopped
/// after the file, the table unreadable at the time, a token from before attestations) is
/// attested by the next run.
fn reconcile_attestation(
    sys: &dyn System,
    s: &ForgeServer,
    name: &str,
    role: ForgeRole,
    file: &std::path::Path,
    issuer: Option<&nkeys::KeyPair>,
    out: &mut Log<'_>,
) -> Result<()> {
    let Some(issuer) = issuer else {
        out.status(format!("token {name}: its attestation would be made"));
        return Ok(());
    };
    let token = super::read_token(sys, file)?;
    let attest = super::attest::beside(file);
    if let Ok(text) = sys.read_to_string(&attest)
        && super::attest::verify(&text, &token, name, role, &issuer.public_key()).is_ok()
    {
        out.status(format!("token {name}: attestation present"));
        return Ok(());
    }
    let handle = super::attest::last_eight(&token);
    let found = match super::scopes::recorded_tokens(sys, s) {
        Ok(rows) => {
            let mine: Vec<_> = rows
                .into_iter()
                .filter(|r| r.user == name && r.last_eight == handle)
                .collect();
            match mine.as_slice() {
                [one] => Ok(one.scopes.clone()),
                [] => Err("the forge's table has no such token for this user".to_string()),
                _ => Err("more than one token of this user ends the same way".to_string()),
            }
        }
        Err(e) => Err(e),
    };
    match found {
        Ok(scopes) => {
            let text = super::attest::render(&token, name, role, &scopes, issuer)
                .map_err(other)?;
            let change = format!(
                "token {name}: attested [{}]; deliver it with `hgl-ai forge credential install --from - --attest {}` as the bridge's user on its host (the token file on standard input)",
                scopes.join(","),
                attest.display()
            );
            out.intend(
                &change,
                &Postcondition::Token {
                    user: name.to_string(),
                },
            )?;
            sys.write(&attest, text.as_bytes(), 0o644)
                .map_err(io_at(&attest))?;
            out.change(&change)?;
        }
        Err(why) => out.status(format!(
            "token {name}: NOT attested ({why}); no host will accept it until `hgl-ai forge provision` can attest it (it needs sqlite3 and read access to the database)"
        )),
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
    http: &Client,
    dry: bool,
    admin: &str,
    owner: &str,
    repo: &str,
    code_owner: &str,
    out: &mut Log<'_>,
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
        set_permission(
            http,
            dry,
            admin,
            owner,
            repo,
            code_owner,
            "admin",
            Postcondition::CodeOwner { repo: repo.into() },
            out,
        )
        .await?;
    }
    out.status(format!(
        "repo {repo}: code owner {code_owner} administers it"
    ));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn set_permission(
    http: &Client,
    dry: bool,
    admin: &str,
    owner: &str,
    repo: &str,
    user: &str,
    permission: &str,
    postcondition: Postcondition,
    out: &mut Log<'_>,
) -> Result<()> {
    let path = format!("/repos/{owner}/{repo}/collaborators/{user}");
    let current = call(http, dry, Req::get(format!("{path}/permission"), admin)).await?;
    if current.ok()
        && current
            .json()
            .as_ref()
            .and_then(|v| v["permission"].as_str())
            .is_some_and(|p| p == permission || permission == "admin" && p == "owner")
    {
        return Ok(());
    }
    if !current.ok() && current.status != 404 {
        return Err(refused(&format!("GET {path}/permission"), &current));
    }
    let body = json!({ "permission": permission }).to_string();
    let change = format!("repo {repo}: collaborator {user} permission set to {permission}");
    out.intend(&change, &postcondition)?;
    let r = call(http, dry, Req::with("PUT", path.clone(), admin, &body)).await?;
    if !r.ok() {
        return Err(refused(&format!("PUT {path}"), &r));
    }
    out.change(&change)?;
    Ok(())
}

/// Does the rule on the forge have every field of `wanted`? The order of names in a list
/// means nothing: the forge keeps its own.
fn protection_matches(existing: &Value, wanted: &Value) -> bool {
    protection_differences(existing, wanted).is_some_and(|d| d.is_empty())
}

/// The fields of `wanted` that the rule on the forge has otherwise; `None` when `wanted`
/// is no set of fields.
pub(crate) fn protection_differences<'a>(
    existing: &Value,
    wanted: &'a Value,
) -> Option<Vec<&'a str>> {
    let sorted = |v: &Value| {
        let mut v = v.clone();
        if let Some(names) = v.as_array_mut() {
            names.sort_by_key(Value::to_string);
        }
        v
    };
    Some(
        wanted
            .as_object()?
            .iter()
            .filter(|(key, value)| existing.get(*key).map(sorted) != Some(sorted(value)))
            .map(|(key, _)| key.as_str())
            .collect(),
    )
}

/// Everyone who may push: the lander, then the configured extra names.
pub(crate) fn push_names<'a>(lander: &'a str, extra: &'a [String]) -> Vec<&'a str> {
    std::iter::once(lander)
        .chain(extra.iter().map(String::as_str).filter(|n| *n != lander))
        .collect()
}

/// The fields this install owns under `protection`: the landing fields with the extra push
/// users, and the merge, approval and up-to-date settings only when one of them is set.
pub(crate) fn configured_fields(lander: &str, protection: &ForgeProtection) -> Value {
    let mut fields = landing_fields(lander);
    fields["push_whitelist_usernames"] = json!(push_names(lander, &protection.push_users));
    if !has_enforced_settings(protection) {
        return fields;
    }
    if !protection.merge_users.is_empty() || !protection.merge_teams.is_empty() {
        fields["merge_whitelist_usernames"] = json!(protection.merge_users);
        fields["merge_whitelist_teams"] = json!(protection.merge_teams);
    }
    fields["required_approvals"] = json!(protection.required_approvals);
    fields["block_on_outdated_branch"] = json!(protection.require_up_to_date);
    fields
}

/// Is anything set beyond who may push? Extra push users alone must not make this install
/// own the approvals of a rule.
pub(crate) fn has_enforced_settings(protection: &ForgeProtection) -> bool {
    !protection.merge_users.is_empty()
        || !protection.merge_teams.is_empty()
        || protection.require_up_to_date
        || protection.required_approvals != 0
}

#[allow(clippy::too_many_arguments)]
async fn protect(
    http: &Client,
    dry: bool,
    admin: &str,
    owner: &str,
    repo: &str,
    branch: &str,
    lander: &str,
    protection: &ForgeProtection,
    out: &mut Log<'_>,
) -> Result<()> {
    let base = format!("/repos/{owner}/{repo}/branch_protections");
    let existing = call(http, dry, Req::get(format!("{base}/{branch}"), admin)).await?;
    // An existing rule is changed in the owned fields only: its status checks, signing and
    // file patterns, and its approvals when none are configured, are somebody's policy.
    let fields = configured_fields(lander, protection);
    let (method, path, verb, body) = match existing.status {
        200 if existing
            .json()
            .as_ref()
            .is_some_and(|v| protection_matches(v, &fields)) =>
        {
            out.status(format!("repo {repo}: {branch} protection unchanged"));
            return Ok(());
        }
        200 => ("PATCH", format!("{base}/{branch}"), "updated", fields),
        404 => ("POST", base.clone(), "created", named(branch, fields)),
        _ => return Err(refused(&format!("GET {base}/{branch}"), &existing)),
    };
    let pushes = push_names(lander, &protection.push_users).join(", ");
    // Status names are configuration for the landing slices, not forge enforcement yet.
    let set = if !has_enforced_settings(protection) {
        if protection.push_users.is_empty() {
            format!("only {lander} pushes or merges")
        } else {
            format!("only {pushes} may push, only {lander} merges")
        }
    } else {
        format!(
            "merge access, approvals and up-to-date policy set; only {pushes} may push{}",
            if protection.required_statuses.is_empty() {
                ""
            } else {
                "; required status names recorded, not enforced"
            }
        )
    };
    let change = format!("repo {repo}: {branch} protection {verb}: {set}");
    out.intend(&change, &Postcondition::Protection { repo: repo.into() })?;
    let r = call(
        http,
        dry,
        Req::with(method, path.clone(), admin, &body.to_string()),
    )
    .await?;
    if !r.ok() {
        return Err(refused(&format!("{method} {path}"), &r));
    }
    out.change(&change)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::forge::api::testutil::{BASE, api_path, reply, scripted, token};
    use crate::sys::{Output, fake::Fake};
    use hgl_ai_forge::http::Method;
    use hgl_ai_forge::http::scripted::Scripted;
    use std::sync::Arc;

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

    fn inventory() -> Forge {
        toml::from_str(
            r##"
statuses = ["linux"]
[teams.maintainers]
permission = "admin"
members = ["owner"]
[labels.ready]
color = "#0E8A16"
description = "Ready to take"
[repositories.one]
make = true
teams = []
labels = ["ready"]
[repositories.one.protection]
merge_users = ["lander"]
merge_teams = ["maintainers"]
required_statuses = ["linux"]
require_up_to_date = true
required_approvals = 1
"##,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn the_builtin_owner_team_is_adopted_and_attached_by_its_forge_name() {
        let inventory: Forge = toml::from_str(
            r#"
[teams.owners]
permission = "admin"
members = ["owner"]
[repositories.one]
adopt = true
teams = ["owners"]
"#,
        )
        .unwrap();
        let owner_team = json!({"id":1,"name":"Owners","permission":"owner"});
        assert!(name_matches(&owner_team, "owners"));
        assert!(team_permission_matches(
            &owner_team,
            ForgeTeamPermission::Admin
        ));
        let (http, _) = scripted(move |r| {
            assert_eq!(
                r.method,
                Method::Get,
                "the owner team needs no patch: {r:?}"
            );
            let Some(path) = api_path(r.url) else {
                unreachable!()
            };
            match path {
                "/orgs/fleet/teams?limit=50&page=1" => reply(200, &json!([owner_team]).to_string()),
                "/teams/1/members?limit=50&page=1" => reply(200, r#"[{"login":"owner"}]"#),
                other => panic!("unscripted GET {other}"),
            }
        });
        let mut out = Log::default();
        let teams = ensure_teams(
            &http,
            false,
            "admin",
            "fleet",
            &inventory,
            &BTreeSet::from(["owners".to_string()]),
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(teams["owners"], "Owners");

        let (http, _) = scripted(|r| {
            let Some(path) = api_path(r.url) else {
                unreachable!()
            };
            match (r.method, path) {
                (Method::Get, "/repos/fleet/one/teams") => reply(200, "[]"),
                (Method::Put, "/repos/fleet/one/teams/Owners") => reply(204, ""),
                other => panic!("unscripted {other:?}"),
            }
        });
        ensure_repository_teams(
            &http,
            false,
            "admin",
            "fleet",
            "one",
            &inventory.repositories["one"],
            &teams,
            &mut out,
        )
        .await
        .unwrap();
    }

    #[test]
    fn sub_admin_team_create_and_permission_patch_include_repository_units() {
        for create in [false, true] {
            let body = team_body("writers", ForgeTeamPermission::Write, create);
            assert_eq!(body["units"], json!(TEAM_UNITS));
            assert_eq!(body["permission"], json!("write"));
            assert_eq!(body.get("includes_all_repositories").is_some(), create);
        }
        let admin = team_body("owners", ForgeTeamPermission::Admin, true);
        assert!(admin.get("units").is_none());
    }

    #[test]
    fn repository_team_problems_match_the_provision() {
        let wanted: BTreeSet<&str> = BTreeSet::from(["maintainers"]);
        let managed: BTreeSet<&str> = BTreeSet::from(["maintainers", "reviewers"]);
        let existing = |v: Value| -> Vec<Value> { v.as_array().unwrap().clone() };
        // Attached as wanted: clean.
        let (missing, detached) = repository_team_problems(
            &existing(json!([{"name": "maintainers"}])),
            &wanted,
            &managed,
        );
        assert!(missing.is_empty() && detached.is_empty());
        // A wanted team that is not attached, and a managed team attached but no longer wanted.
        let (missing, detached) =
            repository_team_problems(&existing(json!([{"name": "reviewers"}])), &wanted, &managed);
        assert_eq!(missing, ["maintainers"]);
        assert_eq!(detached, ["reviewers"]);
        // An unmanaged attachment and the includes-all team are left alone.
        let (missing, detached) = repository_team_problems(
            &existing(json!([
                {"name": "Owners", "includes_all_repositories": true},
                {"name": "visitors"},
                {"name": "reviewers"},
            ])),
            &wanted,
            &managed,
        );
        assert_eq!(missing, ["maintainers"]);
        assert_eq!(detached, ["reviewers"]);
        // The built-in owner team satisfies its configured name.
        let (missing, detached) = repository_team_problems(
            &existing(json!([{"name": "Owners"}])),
            &BTreeSet::from(["owners"]),
            &BTreeSet::from(["owners"]),
        );
        assert!(missing.is_empty(), "{missing:?}");
        assert!(detached.is_empty(), "{detached:?}");
    }

    #[tokio::test]
    async fn a_team_inventory_without_an_organization_fails_before_any_change() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = fake_with_admin(dir.path());
        let (http, transport) = scripted(|r| {
            assert_eq!(r.method, Method::Get);
            assert_eq!(r.url, format!("{BASE}/orgs/fleet"));
            assert!(r.authorization.is_some());
            assert!(!format!("{r:?}").contains("admintoken"));
            reply(404, "{}")
        });
        let error = provision_with_inventory(&sys, &f, &inventory(), &http)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("owner fleet is not an organization"),
            "{error}"
        );
        assert!(error.contains("create it before"), "{error}");
        assert_eq!(transport.seen().len(), 1);
        assert!(sys.runs().is_empty(), "{:?}", sys.runs());
        assert!(!dir.path().join("tokens").exists());
        assert!(!dir.path().join("attest.seed").exists());
    }

    #[tokio::test]
    async fn a_fresh_declarative_inventory_makes_a_repository_team_label_and_protection() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = forge(dir.path());
        f.users.retain(|u| u.role == ForgeRole::Lander);
        let sys = fake_with_admin(dir.path());
        let (http, transport) = scripted(|r| {
            let Some(path) = api_path(r.url) else {
                unreachable!()
            };
            match (r.method, path) {
                (Method::Get, "/users/lander") => reply(200, "{}"),
                (Method::Get, "/orgs/fleet/teams?limit=50&page=1") => reply(200, "[]"),
                (Method::Post, "/orgs/fleet/teams") => reply(201, r#"{"id":7}"#),
                (Method::Get, "/teams/7/members?limit=50&page=1") => reply(200, "[]"),
                (Method::Put, "/teams/7/members/owner") => reply(204, ""),
                (Method::Get, "/repos/fleet/one") => reply(404, "{}"),
                (Method::Get, "/orgs/fleet") => reply(200, "{}"),
                (Method::Post, "/orgs/fleet/repos") => reply(201, "{}"),
                (Method::Get, "/repos/fleet/one/collaborators/lander/permission") => {
                    reply(200, r#"{"permission":"write"}"#)
                }
                (Method::Get, "/repos/fleet/one/teams") => reply(200, "[]"),
                (Method::Put, "/repos/fleet/one/teams/maintainers") => reply(204, ""),
                (Method::Get, "/repos/fleet/one/labels?limit=50&page=1") => reply(200, "[]"),
                (Method::Post, "/repos/fleet/one/labels") => reply(201, "{}"),
                (Method::Get, "/repos/fleet/one/branch_protections/main") => reply(404, "{}"),
                (Method::Post, "/repos/fleet/one/branch_protections") => reply(201, "{}"),
                (Method::Get, "/repos/fleet/gone") => reply(404, "{}"),
                other => panic!("unscripted {other:?}"),
            }
        });
        let lines = provision_with_inventory(&sys, &f, &inventory(), &http)
            .await
            .unwrap()
            .join("\n");
        assert!(lines.contains("team maintainers: created"), "{lines}");
        assert!(lines.contains("repo one: created"), "{lines}");
        assert!(lines.contains("label ready created"), "{lines}");
        assert!(
            lines.contains("required status names recorded, not enforced"),
            "{lines}"
        );
        let seen = transport.seen();
        let protection = seen
            .iter()
            .find(|r| r.method == Method::Post && r.url.contains("branch_protections"))
            .and_then(|r| r.body.as_ref())
            .unwrap();
        assert_eq!(protection["required_approvals"], json!(1));
        assert_eq!(protection["block_on_outdated_branch"], json!(true));
        assert!(protection.get("enable_status_check").is_none());
        assert!(protection.get("status_check_contexts").is_none());
    }

    #[tokio::test]
    async fn an_unchanged_declarative_inventory_sends_no_writes() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = forge(dir.path());
        f.users.retain(|u| u.role == ForgeRole::Lander);
        let sys = fake_with_admin(dir.path());
        sys.write(&dir.path().join("tokens/lander"), b"freshtoken\n", 0o600)
            .unwrap();
        let team = json!({"id":7,"name":"maintainers","permission":"admin"});
        let label = json!({"id":9,"name":"ready","color":"#0e8a16","description":"Ready to take"});
        let mut protection =
            configured_fields("lander", &inventory().repositories["one"].protection);
        protection["enable_status_check"] = json!(true);
        protection["status_check_contexts"] = json!(["hand-policy"]);
        protection["require_signed_commits"] = json!(true);
        let (http, transport) = scripted(move |r| {
            assert_eq!(r.method, Method::Get, "a no-op run writes: {r:?}");
            let Some(path) = api_path(r.url) else {
                unreachable!()
            };
            match path {
                "/users/lander" => reply(200, "{}"),
                "/orgs/fleet" => reply(200, "{}"),
                "/orgs/fleet/teams?limit=50&page=1" => reply(200, &json!([team]).to_string()),
                "/teams/7/members?limit=50&page=1" => reply(200, r#"[{"login":"owner"}]"#),
                "/repos/fleet/one" => reply(200, "{}"),
                "/repos/fleet/one/collaborators/lander/permission" => {
                    reply(200, r#"{"permission":"write"}"#)
                }
                "/repos/fleet/one/teams" => reply(200, &json!([team]).to_string()),
                "/repos/fleet/one/labels?limit=50&page=1" => {
                    reply(200, &json!([label]).to_string())
                }
                "/repos/fleet/one/branch_protections/main" => reply(200, &protection.to_string()),
                "/repos/fleet/gone" => reply(404, "{}"),
                other => panic!("unscripted GET {other}"),
            }
        });
        let lines = provision_with_inventory(&sys, &f, &inventory(), &http)
            .await
            .unwrap()
            .join("\n");
        assert!(lines.contains("protection unchanged"), "{lines}");
        assert!(transport.seen().iter().all(|r| r.method == Method::Get));
    }

    #[tokio::test]
    async fn configured_protection_repairs_drift_without_touching_checks_or_signing() {
        let inventory = inventory();
        let protection = &inventory.repositories["one"].protection;
        let existing = json!({
            "merge_whitelist_usernames": ["someone"],
            "required_approvals": 4,
            "block_on_outdated_branch": false,
            "enable_status_check": true,
            "status_check_contexts": ["hand-policy"],
            "require_signed_commits": true,
        });
        let (http, transport) = scripted(move |r| match r.method {
            Method::Get => reply(200, &existing.to_string()),
            Method::Patch => reply(200, "{}"),
            other => panic!("unscripted {other:?}"),
        });
        let mut out = Log::default();
        protect(
            &http, false, "admin", "fleet", "one", "main", "lander", protection, &mut out,
        )
        .await
        .unwrap();
        let seen = transport.seen();
        let patch = seen.iter().find(|r| r.method == Method::Patch).unwrap();
        let body = patch.body.as_ref().unwrap();
        assert_eq!(body["merge_whitelist_usernames"], json!(["lander"]));
        assert_eq!(body["required_approvals"], json!(1));
        assert_eq!(body["block_on_outdated_branch"], json!(true));
        for untouched in [
            "enable_status_check",
            "status_check_contexts",
            "require_signed_commits",
        ] {
            assert!(body.get(untouched).is_none(), "{untouched}");
        }
    }

    /// A forge with no users yet and one repository, `one`.
    fn empty_forge_with_log() -> (Client, Arc<Scripted>) {
        let made = Mutex::new(false);
        scripted(move |r| {
            let Some(path) = api_path(r.url) else {
                unreachable!()
            };
            match (r.method, path) {
                (Method::Get, p) if p.starts_with("/users/") => {
                    reply(if *made.lock().unwrap() { 200 } else { 404 }, "{}")
                }
                (Method::Get, "/repos/fleet/one") => reply(200, "{}"),
                (Method::Get, "/repos/fleet/gone") => reply(404, "{}"),
                (Method::Get, p) if p.contains("/collaborators/") => reply(404, "{}"),
                (Method::Put, _) => reply(204, ""),
                (Method::Get, p) if p.contains("branch_protections") => reply(404, "{}"),
                (Method::Post, p) if p.ends_with("branch_protections") => reply(201, "{}"),
                other => panic!("unscripted {other:?}"),
            }
        })
    }

    fn empty_forge() -> Client {
        empty_forge_with_log().0
    }

    #[tokio::test]
    async fn a_fresh_forge_gets_users_tokens_permissions_and_protection() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = fake_with_admin(dir.path());
        let (http, transport) = empty_forge_with_log();
        let lines = provision(&sys, &f, &http).await.unwrap();
        let text = lines.join("\n");
        assert!(text.contains("user lander (lander): created"), "{text}");
        assert!(text.contains("repo gone: absent; skipped"), "{text}");
        assert!(text.contains("only lander pushes or merges"), "{text}");
        assert!(!text.contains("freshtoken"), "a token is never reported");
        // The bridge token is a file of mode 0600 with the role's scopes asked for.
        let token_file = dir.path().join("tokens/bridge-a");
        assert_eq!(
            sys.read_to_string(&token_file).unwrap().trim(),
            "freshtoken"
        );
        assert_eq!(sys.mode(&token_file).unwrap(), 0o600);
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
        let seen = transport.seen();
        let put = |u: &str| {
            seen.iter()
                .find(|r| r.method == Method::Put && r.url.contains(&format!("collaborators/{u}")))
                .and_then(|r| r.body.as_ref())
                .map(|b| serde_json::to_string(b).unwrap())
                .unwrap()
        };
        assert_eq!(put("builder-a"), r#"{"permission":"read"}"#);
        assert_eq!(put("bridge-a"), r#"{"permission":"write"}"#);
        // The protection names the lander alone.
        let v = seen
            .iter()
            .find(|r| r.method == Method::Post && r.url.contains("branch_protections"))
            .and_then(|r| r.body.as_ref())
            .unwrap();
        assert_eq!(v["push_whitelist_usernames"], json!(["lander"]));
        assert_eq!(v["merge_whitelist_usernames"], json!(["lander"]));
        assert_eq!(v["apply_to_admins"], json!(true));
        assert!(
            !seen
                .iter()
                .any(|r| token(r.authorization.as_deref()) != Some("admintoken")),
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
        let (http, _) = scripted(|r| match (r.method, r.url) {
            (Method::Get, p) if p.contains("/users/") => reply(200, "{}"),
            (Method::Get, p) if p.contains("branch_protections/main") => reply(200, "{}"),
            (Method::Get, p) if p.contains("/repos/fleet/one") => reply(200, "{}"),
            (Method::Get, _) => reply(404, "{}"),
            (Method::Put, _) => reply(204, ""),
            (Method::Patch, _) => reply(200, "{}"),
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
        let (http, transport) = scripted(|r| match (r.method, r.url) {
            (Method::Get, p) if p.contains("/users/") => reply(200, "{}"),
            (Method::Get, p) if p.contains("branch_protections/main") => reply(
                200,
                r#"{"required_approvals":2,"enable_status_check":true,"require_signed_commits":true,
                    "push_whitelist_usernames":["lander","someone"],"apply_to_admins":false}"#,
            ),
            (Method::Get, p) if p.contains("/repos/fleet/one") => reply(200, "{}"),
            (Method::Get, _) => reply(404, "{}"),
            (Method::Put, _) => reply(204, ""),
            (Method::Patch, _) => reply(200, "{}"),
            other => panic!("unscripted {other:?}"),
        });
        provision(&sys, &f, &http).await.unwrap();
        let seen = transport.seen();
        let patch = seen.iter().find(|r| r.method == Method::Patch).unwrap();
        let v = patch.body.as_ref().unwrap();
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

    /// hgl-ai#3294: two repositories, one names an extra push user. `rule` is what the forge
    /// has for both; the answer is the push and merge lists each write sent, by repository.
    async fn provisioned_lists(rule: Option<Value>) -> Vec<(String, Value, Value)> {
        let dir = tempfile::tempdir().unwrap();
        let mut f = forge(dir.path());
        f.repos = vec!["one".into(), "two".into()];
        f.users.retain(|u| u.role == ForgeRole::Lander);
        let sys = fake_with_admin(dir.path());
        let inventory: Forge = toml::from_str(
            r#"
[repositories.one]
adopt = true
[repositories.one.protection]
push_users = ["extra"]
[repositories.two]
adopt = true
"#,
        )
        .unwrap();
        let (http, transport) = scripted(move |r| match (r.method, r.url) {
            (Method::Get, p) if p.contains("branch_protections/main") => match &rule {
                Some(rule) => reply(200, &rule.to_string()),
                None => reply(404, "{}"),
            },
            (Method::Get, p) if p.contains("/labels") => reply(200, "[]"),
            (Method::Get, _) => reply(200, "{}"),
            (Method::Put, _) => reply(204, ""),
            (Method::Patch, _) => reply(200, "{}"),
            (Method::Post, _) => reply(201, "{}"),
            other => panic!("unscripted {other:?}"),
        });
        provision_with_inventory(&sys, &f, &inventory, &http)
            .await
            .unwrap();
        transport
            .seen()
            .iter()
            .filter(|r| r.method != Method::Get && r.url.contains("branch_protections"))
            .map(|r| {
                let b = r.body.as_ref().unwrap();
                assert!(b.get("required_approvals").is_none(), "{b}");
                let repo = if r.url.contains("/one/") {
                    "one"
                } else {
                    "two"
                };
                (
                    repo.to_string(),
                    b["push_whitelist_usernames"].clone(),
                    b["merge_whitelist_usernames"].clone(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn an_extra_push_user_is_written_and_kept_on_its_repository_only() {
        let one = || {
            (
                "one".to_string(),
                json!(["lander", "extra"]),
                json!(["lander"]),
            )
        };
        let two = || ("two".to_string(), json!(["lander"]), json!(["lander"]));
        assert_eq!(provisioned_lists(None).await, [one(), two()]);
        let rule = |push: Value| {
            let mut rule = protection_body("main", "lander");
            rule["push_whitelist_usernames"] = push;
            Some(rule)
        };
        // Kept as the forge lists it, in any order; the other repository loses the name.
        for push in [json!(["lander", "extra"]), json!(["extra", "lander"])] {
            assert_eq!(provisioned_lists(rule(push)).await, [two()]);
        }
        assert_eq!(provisioned_lists(rule(json!(["lander"]))).await, [one()]);
        assert_eq!(
            provisioned_lists(rule(json!(["lander", "other"]))).await,
            [one(), two()]
        );
    }

    #[test]
    fn the_lander_named_again_as_a_push_user_is_written_once() {
        let extra = ["lander".to_string(), "extra".to_string()];
        assert_eq!(push_names("lander", &extra), ["lander", "extra"]);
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
        let (http, transport) = scripted(|r| match (r.method, r.url) {
            (Method::Get, p) if p.contains("/users/") => reply(200, "{}"),
            (Method::Get, p) if p.contains("branch_protections") => reply(404, "{}"),
            (Method::Get, p) if p.contains("/repos/fleet/one") => reply(200, "{}"),
            (Method::Get, _) => reply(404, "{}"),
            (Method::Put, _) => reply(204, ""),
            (Method::Post, _) => reply(201, "{}"),
            other => panic!("unscripted {other:?}"),
        });
        let lines = provision(&sys, &f, &http).await.unwrap().join("\n");
        assert!(
            lines.contains("code owner codeowner administers it"),
            "{lines}"
        );
        {
            let seen = transport.seen();
            let put = seen
                .iter()
                .find(|r| r.method == Method::Put && r.url.contains("collaborators/codeowner"))
                .unwrap();
            assert_eq!(
                put.body
                    .as_ref()
                    .map(|b| serde_json::to_string(b).unwrap())
                    .as_deref(),
                Some(r#"{"permission":"admin"}"#)
            );
        }
        // A code owner the forge does not know stops the run with a clear message.
        let (missing, _) = scripted(|r| match (r.method, r.url) {
            (Method::Get, p) if p.contains("/users/codeowner") => reply(404, "{}"),
            (Method::Get, p) if p.contains("/users/") => reply(200, "{}"),
            (Method::Get, p) if p.contains("/repos/fleet/one") => reply(200, "{}"),
            (Method::Get, _) => reply(404, "{}"),
            (Method::Put, _) => reply(204, ""),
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
        let (http, _) = scripted(|r| match (r.method, r.url) {
            (Method::Get, p) if p.contains("/users/") => reply(200, "{}"),
            (Method::Get, p) if p.contains("/repos/fleet/one") && !p.contains("protect") => {
                reply(200, "{}")
            }
            (Method::Get, _) => reply(404, "{}"),
            (Method::Put, _) => reply(204, ""),
            (Method::Post, _) => reply(201, "{}"),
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
        let (http, transport) = empty_forge_with_log();
        let lines = provision(&dry, &f, &http).await.unwrap();
        assert!(
            lines.iter().any(|l| l.contains("would be issued")),
            "{lines:?}"
        );
        assert!(
            transport.seen().iter().all(|r| r.method == Method::Get),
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
        let (http, _) = scripted(|_| reply(500, "secret-detail"));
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
        // The forge's table has each token with the scopes it was asked for and its last eight.
        sys.on(table_of_the_forge);
        let lines = provision(&sys, &f, &empty_forge())
            .await
            .unwrap()
            .join("\n");
        assert!(!lines.contains("NOT attested"), "{lines}");
        let file = dir.path().join("tokens/bridge-a");
        let text = sys
            .read_to_string(&crate::forge::attest::beside(&file))
            .unwrap();
        // Signed by the issuer key the provision made, whose public half it printed.
        let issuer = sys
            .read_to_string(&dir.path().join("attest.pub"))
            .unwrap()
            .trim()
            .to_string();
        assert!(lines.contains(&format!("issuer key {issuer}")), "{lines}");
        let scopes = crate::forge::attest::verify(
            &text,
            "freshtoken",
            "bridge-a",
            ForgeRole::Bridge,
            &issuer,
        )
        .unwrap();
        assert_eq!(scopes, vec!["read:user", "write:repository", "write:issue"]);
        assert!(
            !text.contains("freshtoken"),
            "the attestation holds no token"
        );
        assert!(lines.contains("--attest"), "{lines}");
        assert_eq!(
            sys.mode(&dir.path().join("attest.seed")).unwrap(),
            0o600,
            "the signing seed is private"
        );
    }

    /// The forge's command and its token table, in one: each token issued is a row of the table
    /// with the scopes asked for and the last eight characters of `freshtoken`.
    fn table_of_the_forge(c: &crate::sys::Cmd) -> Output {
        thread_local! {
            static ISSUED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let line = c.line();
        if line.contains("generate-access-token") {
            let w: Vec<&str> = line.split_whitespace().collect();
            let at = |k: &str| w[w.iter().position(|x| *x == k).unwrap() + 1].to_string();
            ISSUED.with(|i| {
                i.borrow_mut().push(format!(
                    "{}\u{1f}{}\u{1f}{}\u{1f}eshtoken",
                    at("--username"),
                    at("--token-name"),
                    at("--scopes")
                ));
            });
            Output::success("freshtoken\n")
        } else if c.program == "sqlite3" {
            Output::success(format!("{}\n", ISSUED.with(|i| i.borrow().join("\n"))))
        } else {
            Output::success("")
        }
    }

    #[tokio::test]
    async fn a_token_whose_run_stopped_before_its_attestation_is_attested_by_the_next_run() {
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
        // First run: the token is issued and held, and the table cannot be read.
        let issued = std::cell::RefCell::new(Vec::<String>::new());
        sys.on(move |c| {
            let line = c.line();
            if line.contains("generate-access-token") {
                let w: Vec<&str> = line.split_whitespace().collect();
                let at = |k: &str| w[w.iter().position(|x| *x == k).unwrap() + 1].to_string();
                issued.borrow_mut().push(format!(
                    "{}\u{1f}{}\u{1f}{}\u{1f}eshtoken",
                    at("--username"),
                    at("--token-name"),
                    at("--scopes")
                ));
                Output::success("freshtoken\n")
            } else if c.program == "sqlite3" {
                Output::failure(1, "unable to open database file")
            } else {
                Output::success("")
            }
        });
        let lines = provision(&sys, &f, &empty_forge())
            .await
            .unwrap()
            .join("\n");
        assert!(lines.contains("token bridge-a: NOT attested"), "{lines}");
        let file = dir.path().join("tokens/bridge-a");
        assert!(file.exists());
        assert!(!crate::forge::attest::beside(&file).exists());
        // The table can be read now: the same run again finishes the pair and issues nothing.
        let rows = "lander\u{1f}n1\u{1f}read:user,write:repository,write:issue\u{1f}eshtoken\n\
                    bridge-a\u{1f}n2\u{1f}read:user,write:repository,write:issue\u{1f}eshtoken\n\
                    builder-a\u{1f}n3\u{1f}read:user,read:repository,read:issue\u{1f}eshtoken\n";
        sys.on(move |c| {
            if c.program == "sqlite3" {
                Output::success(rows)
            } else {
                Output::success("")
            }
        });
        let before = sys.runs().len();
        let (http, _) = scripted(|r| match (r.method, r.url) {
            (Method::Get, p) if p.contains("/users/") => reply(200, "{}"),
            (Method::Get, p) if p.contains("branch_protections/main") => reply(200, "{}"),
            (Method::Get, p) if p.contains("/repos/fleet/one") => reply(200, "{}"),
            (Method::Get, _) => reply(404, "{}"),
            (Method::Put, _) => reply(204, ""),
            (Method::Patch, _) => reply(200, "{}"),
            other => panic!("unscripted {other:?}"),
        });
        let lines = provision(&sys, &f, &http).await.unwrap().join("\n");
        assert!(!lines.contains("NOT attested"), "{lines}");
        assert!(
            sys.runs()[before..]
                .iter()
                .all(|r| !r.contains("generate-access-token")),
            "no new token: {:?}",
            sys.runs()
        );
        let issuer = sys
            .read_to_string(&dir.path().join("attest.pub"))
            .unwrap()
            .trim()
            .to_string();
        let text = sys
            .read_to_string(&crate::forge::attest::beside(&file))
            .unwrap();
        assert!(
            crate::forge::attest::verify(
                &text,
                "freshtoken",
                "bridge-a",
                ForgeRole::Bridge,
                &issuer
            )
            .is_ok()
        );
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

    #[tokio::test]
    async fn the_issuers_public_half_is_published_from_the_seed_on_retry() {
        let dir = tempfile::tempdir().unwrap();
        let f = forge(dir.path());
        let sys = fake_with_admin(dir.path());
        provision(&sys, &f, &empty_forge()).await.unwrap();
        let public = sys.read_to_string(&dir.path().join("attest.pub")).unwrap();
        // A run stopped after the seed and before the public file; and a public file that says
        // something else.
        for stale in [None, Some("UNOTTHEKEY\n")] {
            match stale {
                None => std::fs::remove_file(dir.path().join("attest.pub")).unwrap(),
                Some(t) => std::fs::write(dir.path().join("attest.pub"), t).unwrap(),
            }
            let seed_before = sys.read_to_string(&dir.path().join("attest.seed")).unwrap();
            provision(&sys, &f, &empty_forge_with_users_present())
                .await
                .unwrap();
            assert_eq!(
                sys.read_to_string(&dir.path().join("attest.pub")).unwrap(),
                public,
                "the same key, published again"
            );
            assert_eq!(
                sys.read_to_string(&dir.path().join("attest.seed")).unwrap(),
                seed_before,
                "the seed is never replaced"
            );
        }
    }

    /// A forge where every user and the protection already exist.
    fn empty_forge_with_users_present() -> Client {
        scripted(|r| match (r.method, r.url) {
            (Method::Get, p) if p.contains("/users/") => reply(200, "{}"),
            (Method::Get, p) if p.contains("branch_protections/main") => reply(200, "{}"),
            (Method::Get, p) if p.contains("/repos/fleet/one") => reply(200, "{}"),
            (Method::Get, _) => reply(404, "{}"),
            (Method::Put, _) => reply(204, ""),
            (Method::Patch, _) => reply(200, "{}"),
            other => panic!("unscripted {other:?}"),
        })
        .0
    }
}
