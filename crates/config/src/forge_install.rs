//! `[forge_install]`: how this host installs, provisions and checks the internal forge
//! (docs/design.md §12, FORGE-3, FORGE-4, FORGE-19). It is private to the install: the
//! shared `[forge]` profiles (endpoints, owners, per-repository selection; hgl-ai#839,
//! #847) are not defined here. `Config::resolve_forge_install` is the one place that reads
//! them on the install's behalf: `profile` names the working profile this installation
//! serves, and the owner, the address and the repositories come from it and the fleet
//! inventory. Every name, address and path is configuration; nothing here names a
//! product's host, a repository owner or a user.

use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// A forge user's role: one row of FORGE-4's table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForgeRole {
    /// One per bridge host: task branches, pull requests, comments. Never `main`.
    Bridge,
    /// The coordinator's user on the hub: intake branches and issues.
    Coordinator,
    /// A service that writes for the controller, triage or the architect.
    Service,
    /// A builder: reads.
    Builder,
    /// The lander: the only user that moves `main`.
    Lander,
    /// The release service: the release refs.
    Release,
    /// The owner, as administrator.
    Owner,
}

impl ForgeRole {
    pub const ALL: [ForgeRole; 7] = [
        ForgeRole::Bridge,
        ForgeRole::Coordinator,
        ForgeRole::Service,
        ForgeRole::Builder,
        ForgeRole::Lander,
        ForgeRole::Release,
        ForgeRole::Owner,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ForgeRole::Bridge => "bridge",
            ForgeRole::Coordinator => "coordinator",
            ForgeRole::Service => "service",
            ForgeRole::Builder => "builder",
            ForgeRole::Lander => "lander",
            ForgeRole::Release => "release",
            ForgeRole::Owner => "owner",
        }
    }
}

impl std::fmt::Display for ForgeRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ForgeRole {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        ForgeRole::ALL
            .into_iter()
            .find(|r| r.as_str() == s)
            .ok_or_else(|| {
                format!("unknown forge role `{s}` (bridge, coordinator, service, builder, lander, release or owner)")
            })
    }
}

/// The forge's database. SQLite is the default (docs/install-profiles.md, Forge).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForgeDatabase {
    #[default]
    Sqlite3,
    Postgres,
}

/// A forge user the hub provisions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeUser {
    pub name: String,
    pub role: ForgeRole,
}

/// This host's own forge token (a bridge host's, a builder's, the lander's).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeCredential {
    pub user: String,
    pub role: ForgeRole,
    /// A file of mode 0600 that holds the token and nothing else.
    pub file: String,
}

/// The forge service itself (the hub host only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeServer {
    /// Where the service listens: `host:port`. The hub's own address, never a public one.
    pub listen: String,
    /// The OS user and group the service runs as.
    pub run_user: String,
    /// The service's work path: repositories, database, `app.ini`, tokens.
    pub data_dir: String,
    #[serde(default)]
    pub database: ForgeDatabase,
    /// Where releases are downloaded from: `<base>/v<version>/<asset>`.
    pub download_base: String,
    /// A listing of releases (a JSON array of objects with `tag_name`), read anonymously
    /// by `doctor` and the upgrade step to find the latest of the LTS line.
    pub releases_url: String,
    /// The owner's administrator token (mode 0600); provisioning and `doctor` on the hub.
    pub admin_token_file: String,
    /// Where releases are installed: root's, apart from the data directory the service
    /// owns. Absent: `/opt/<product>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin_dir: Option<String>,
    /// Where the service unit is written.
    #[serde(default = "default_unit_dir")]
    pub unit_dir: String,
    /// The service manager's command (`systemctl`). A path or a bare name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_manager: Option<String>,
}

fn default_unit_dir() -> String {
    "/etc/systemd/system".into()
}

/// Where a confined turn stands (FORGE-19): in the interim a turn fetches from the forge and
/// needs a route and a credential; after cut-over it has neither, and only the bridge does.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SeatAccess {
    #[default]
    Interim,
    Confined,
}

fn default_max_dump_age_secs() -> u64 {
    2 * 3600
}

/// Off-host backup, landing staging, and restore configuration (`[forge_install.backup]`, FORGE-15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeBackup {
    /// Git remote URL template on the second host for each repository's mirror
    /// (for example `ssh://<backup-user>@<backup-host>/<backup-root>/{repo}.git` or a local
    /// bare repository path `<mirror-root>/{repo}.git`). Supports `{owner}` and `{repo}`.
    pub mirror_url: String,
    /// Optional public Git remote URL template synced on release (`release-back.<repo>`,
    /// for example `ssh://<public-user>@<public-host>/{owner}/{repo}.git` or `<public-root>/{repo}.git`).
    /// Supports `{owner}` and `{repo}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    /// Where dumps (and the hub store copy when on this host) are sent on the second host:
    /// a local directory path (`/path`) or a remote target (`user@host:/path`).
    pub off_host_dir: String,
    /// Local staging and metadata directory on the forge host (absent: `<data_dir>/backup`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dump_dir: Option<String>,
    /// Hub JetStream `store_dir` when the hub runs on the same host as the forge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_store_dir: Option<String>,
    /// Maximum age of the newest dump in seconds before `doctor` fails (default 7200 = 2 hours).
    #[serde(default = "default_max_dump_age_secs")]
    pub max_dump_age_secs: u64,
}

impl ForgeBackup {
    /// The mirror remote URL for `owner/repo` (`mirror_url` with `{owner}` and `{repo}` filled in).
    pub fn mirror_url_for(&self, owner: &str, repo: &str) -> String {
        self.mirror_url
            .replace("{owner}", owner)
            .replace("{repo}", repo)
    }

    /// The optional public remote URL for `owner/repo` (`public_url` with `{owner}` and `{repo}` filled in).
    pub fn public_url_for(&self, owner: &str, repo: &str) -> Option<String> {
        self.public_url
            .as_deref()
            .map(|u| u.replace("{owner}", owner).replace("{repo}", repo))
    }

    /// Local directory where dumps and `latest.json` are staged.
    pub fn dump_dir_for(&self, s: &ForgeServer) -> std::path::PathBuf {
        match &self.dump_dir {
            Some(d) => std::path::PathBuf::from(d),
            None => std::path::PathBuf::from(s.data_dir.trim_end_matches('/')).join("backup"),
        }
    }
}

impl ForgeServer {
    /// The service manager's command: `systemctl` unless configured.
    pub fn manager(&self) -> &str {
        self.service_manager.as_deref().unwrap_or("systemctl")
    }

    /// Where releases are installed.
    pub fn bin_dir(&self, product: &str) -> String {
        self.bin_dir
            .clone()
            .unwrap_or_else(|| format!("/opt/{product}"))
    }
}

/// What the shared resolver gives an installation (or the fleet inventory, with no `[forge]`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallTarget {
    pub owner: String,
    pub web_base: String,
    /// The profile's API base; empty with no profile.
    pub api_base: String,
    /// Each repository's clone URL as the profile gives it.
    pub clone_urls: std::collections::BTreeMap<String, String>,
    /// The repositories this installation may serve.
    pub repos: Vec<String>,
    /// A named profile bounds `repos` and the owner; the legacy inventory does not.
    pub bounded: bool,
}

/// `[forge_install]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeInstall {
    /// The product's name, for messages and the service unit (kept in configuration:
    /// the product is the owner's decision, design §12.10 A).
    pub product: String,
    /// The LTS line's major version, such as `15`.
    pub lts_line: String,
    /// The installed version, such as `15.0.12`.
    pub version: String,
    /// The shared `[forge]` profile this installation serves: its owner, its `web_base` and
    /// its repositories (those of `[github] repos` that resolve to it) are this forge's.
    /// Absent: no `[forge]` is in use and `owner`, `url` and `[github] repos` are.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// The forge's base URL, as clients and the service's own links see it. Absent with a
    /// `profile`: the profile's `web_base`. Given: it wins (the address the install and its
    /// checks use, which may differ from the public link base).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub url: String,
    /// The account that owns the repositories; absent: `[github] owner`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The repositories this installation provisions; absent: `[github] repos`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repos: Vec<String>,
    /// The repository code owner (CODEOWNERS): a user that must exist on the forge and
    /// administer each repository. Independent of the bot and release identities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_owner: Option<String>,
    /// This host's seat access (FORGE-19).
    #[serde(default)]
    pub seat_access: SeatAccess,
    /// The public key (an NKey, `U...`) of the forge's issuer: the hub signs each token's scope
    /// record with it, and a host that holds or places a token verifies that record with it.
    /// Public and not secret; `forge provision` prints it. Required where a credential is held.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attestation_key: Option<String>,
    /// Resolved, never configured: the service's public URL (`ROOT_URL`): the profile's
    /// `web_base`, which `url` (the host's own connection address) does not replace.
    #[serde(skip)]
    pub public_url: String,
    /// Resolved: the profile's API base, when no `url` override replaces the connection address.
    #[serde(skip)]
    pub api_base: String,
    /// Resolved: each repository's clone URL as the profile gives it (same rule as `api_base`).
    #[serde(skip)]
    pub clone_urls: std::collections::BTreeMap<String, String>,
    /// The command line that runs a program the way a turn is run on this host, which
    /// `doctor` puts in front of the forge probe to see what a turn can do. An unconfined
    /// host may use `["/usr/bin/env"]`. Absent: the turn's context is not probed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seat_launcher: Vec<String>,
    #[serde(default = "default_main")]
    pub main_branch: String,
    /// Where the product's binary is installed.
    pub binary: String,
    /// The hub host's service; absent on a host that only holds a token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<ForgeServer>,
    /// The users the hub provisions (hub host only).
    #[serde(default, rename = "user", skip_serializing_if = "Vec::is_empty")]
    pub users: Vec<ForgeUser>,
    /// This host's own token, checked by `doctor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<ForgeCredential>,
    /// Off-host backup, landing staging, and restore configuration (FORGE-15).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<ForgeBackup>,
}

fn default_main() -> String {
    "main".into()
}

fn name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 40
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
        && !s.starts_with(['-', '.'])
        && !s.ends_with('.')
}

/// The numbers of `15.0.12` (`MAJOR.MINOR.PATCH`), a `v` prefix and a `+build` suffix
/// ignored.
pub fn parse_version(v: &str) -> Option<(u32, u32, u32)> {
    let core = v.trim().trim_start_matches('v');
    let core = core.split(['+', '-']).next()?;
    let mut it = core.split('.');
    let major = it.next()?.parse().ok()?;
    let minor = it.next()?.parse().ok()?;
    let patch = it.next()?.parse().ok()?;
    it.next().is_none().then_some((major, minor, patch))
}

/// A URL of `http` or `https` with a host, an optional port and path, and no credentials,
/// query or fragment.
pub fn plain_url(u: &str) -> bool {
    let Some(rest) = u
        .strip_prefix("https://")
        .or_else(|| u.strip_prefix("http://"))
    else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or_default();
    !host.is_empty()
        && !host.contains('@')
        && !rest.contains(['?', '#', ' ', '\\'])
        && rest.bytes().all(|b| b.is_ascii_graphic())
}

impl ForgeInstall {
    pub fn validate(&self) -> Result<(), String> {
        let bad = |field: &str, why: &str| Err(format!("[forge] {field}: {why}"));
        if !name_ok(&self.product) {
            return bad("product", "use [a-z0-9._-]");
        }
        if self.lts_line.is_empty() || !self.lts_line.bytes().all(|b| b.is_ascii_digit()) {
            return bad(
                "lts_line",
                "expected the LTS line's major version, such as 15",
            );
        }
        match parse_version(&self.version) {
            Some((major, _, _)) if major.to_string() == self.lts_line => {}
            Some(_) => return bad("version", "is not on the lts_line"),
            None => return bad("version", "expected MAJOR.MINOR.PATCH"),
        }
        if self.url.is_empty() && self.profile.is_none() {
            return bad(
                "url",
                "set url, or profile (its web_base is then the address)",
            );
        }
        if !self.url.is_empty() && !plain_url(&self.url) {
            return bad(
                "url",
                "expected http(s)://host[:port][/path] with no credentials",
            );
        }
        if self.profile.as_deref().is_some_and(|p| p.trim().is_empty()) {
            return bad("profile", "name a [forge.profiles.<id>]");
        }
        if self.owner.as_deref().is_some_and(|o| !name_ok(o)) {
            return bad("owner", "use [a-z0-9._-]");
        }
        if self.code_owner.as_deref().is_some_and(|o| !name_ok(o)) {
            return bad("code_owner", "use [a-z0-9._-]");
        }
        let mut seen = std::collections::BTreeSet::new();
        for r in &self.repos {
            if !name_ok(r) || !seen.insert(r) {
                return bad("repos", "a repository name is invalid or repeated");
            }
        }
        if self.main_branch.is_empty()
            || self.main_branch.contains(['*', '?', '[', ' ', '/'])
            || !self.main_branch.bytes().all(|b| b.is_ascii_graphic())
        {
            return bad("main_branch", "expected one plain branch name");
        }
        if !self.binary.starts_with('/') {
            return bad("binary", "expected an absolute path");
        }
        if let Some(s) = &self.server {
            if !s.listen.contains(':') || s.listen.contains(['/', ' ']) {
                return bad("server.listen", "expected host:port");
            }
            if !name_ok(&s.run_user) {
                return bad("server.run_user", "use [a-z0-9._-]");
            }
            if !s.data_dir.starts_with('/') {
                return bad("server.data_dir", "expected an absolute path");
            }
            let bin = s.bin_dir(&self.product);
            let data = s.data_dir.trim_end_matches('/');
            if !bin.starts_with('/')
                || bin.contains("/../")
                || bin == data
                || bin.starts_with(&format!("{data}/"))
                || data.starts_with(&format!("{}/", bin.trim_end_matches('/')))
            {
                return bad(
                    "server.bin_dir",
                    "expected an absolute path apart from data_dir: the service owns data_dir, not what it runs",
                );
            }
            if !plain_url(&s.download_base) || !plain_url(&s.releases_url) {
                return bad(
                    "server",
                    "download_base and releases_url must be plain URLs",
                );
            }
            let data = s.data_dir.trim_end_matches('/');
            if !s.admin_token_file.starts_with(&format!("{data}/"))
                || s.admin_token_file.contains("/../")
            {
                return bad(
                    "server.admin_token_file",
                    "expected a file under data_dir (the install hands it to the service user without following links)",
                );
            }
        }
        let mut names = std::collections::BTreeSet::new();
        for u in &self.users {
            if !name_ok(&u.name) || !names.insert(&u.name) {
                return bad("user", "a user name is invalid or repeated");
            }
            if u.role == ForgeRole::Owner {
                return bad("user", "the owner is [forge] owner, made by the install");
            }
        }
        if !self.users.is_empty() {
            if self.server.is_none() {
                return bad(
                    "user",
                    "users are provisioned on the host that has [forge.server]",
                );
            }
            if !self.users.iter().any(|u| u.role == ForgeRole::Lander) {
                return bad("user", "FORGE-4: a lander is needed; only it moves main");
            }
            if self
                .users
                .iter()
                .filter(|u| u.role == ForgeRole::Lander)
                .count()
                > 1
            {
                return bad("user", "FORGE-4: one lander only");
            }
        }
        if self
            .seat_launcher
            .first()
            .is_some_and(|p| !p.starts_with('/'))
            || self.seat_launcher.iter().any(|a| a.is_empty())
        {
            return bad(
                "seat_launcher",
                "expected an absolute program and non-empty arguments",
            );
        }
        if let Some(c) = &self.credential
            && (!name_ok(&c.user) || c.file.trim().is_empty())
        {
            return bad("credential", "a user and a token file are required");
        }
        if let Some(b) = &self.backup {
            let has_bad_chars = |s: &str| {
                s.is_empty()
                    || s.chars().any(|c| c.is_control() || c.is_whitespace())
                    || s.contains("/../")
            };
            let bad_remote_template = |s: &str| {
                has_bad_chars(s)
                    || !s.contains("{repo}")
                    || s.split_once("://").is_some_and(|(_, rest)| {
                        rest.split('/').next().is_some_and(|a| {
                            a.contains('@') && a.split('@').next().is_some_and(|u| u.contains(':'))
                        })
                    })
            };
            if bad_remote_template(&b.mirror_url) {
                return bad(
                    "backup.mirror_url",
                    "expected a template containing {repo} with no whitespace, /../ or embedded password",
                );
            }
            if let Some(p) = &b.public_url
                && bad_remote_template(p)
            {
                return bad(
                    "backup.public_url",
                    "expected a template containing {repo} with no whitespace, /../ or embedded password",
                );
            }
            if has_bad_chars(&b.off_host_dir) {
                return bad(
                    "backup.off_host_dir",
                    "expected a path or user@host:/path with no whitespace or /../",
                );
            }
            if let Some(d) = &b.dump_dir
                && (!d.starts_with('/') || has_bad_chars(d))
            {
                return bad(
                    "backup.dump_dir",
                    "expected an absolute path with no whitespace or /../",
                );
            }
            if let Some(h) = &b.hub_store_dir
                && (!h.starts_with('/') || has_bad_chars(h))
            {
                return bad(
                    "backup.hub_store_dir",
                    "expected an absolute path with no whitespace or /../",
                );
            }
            if b.max_dump_age_secs == 0 {
                return bad("backup.max_dump_age_secs", "expected a positive duration");
            }
        }
        Ok(())
    }

    /// This installation with what the shared resolver (or, with no `[forge]`, the fleet inventory)
    /// gives it: the owner when this section names none, the address when `url` is empty, and
    /// the repositories when it names none (or the subset of them it names).
    pub fn resolve(&self, t: &InstallTarget) -> Result<ForgeInstall, String> {
        let mut r = self.clone();
        // A profile's owner is the one the fleet's own operations use for these repositories:
        // a private owner that says otherwise would provision another account's repositories.
        match (&r.owner, t.bounded && !t.owner.is_empty()) {
            (Some(own), true) if *own != t.owner => {
                return Err(format!(
                    "[forge_install] owner {own} differs from the selected profile's {}: drop it, or serve the profile that has it",
                    t.owner
                ));
            }
            (None, _) if !t.owner.is_empty() => r.owner = Some(t.owner.clone()),
            _ => {}
        }
        match r.owner.as_deref() {
            None => return Err("[forge_install] has no owner and the profile names none".into()),
            Some(o) if !name_ok(o) => {
                return Err(format!("[forge_install] owner {o:?}: use [a-z0-9._-]"));
            }
            Some(_) => {}
        }
        // The address the install and its checks connect to may be this host's own (`url`); the
        // service's public URL stays the profile's web_base, and the profile's API and Git
        // routes are used unless an override replaces the connection address.
        let overridden = !r.url.is_empty();
        r.public_url = if t.web_base.is_empty() {
            r.url.clone()
        } else {
            t.web_base.clone()
        };
        if !overridden {
            r.url = t.web_base.clone();
            r.api_base = t.api_base.clone();
            r.clone_urls = t.clone_urls.clone();
        }
        for u in [&r.url, &r.public_url] {
            if u.is_empty() || !plain_url(u) {
                return Err(
                    "[forge_install] has no usable address: set url, or serve a profile with a web_base"
                        .into(),
                );
            }
        }
        if r.repos.is_empty() {
            r.repos = t.repos.clone();
        } else if t.bounded
            && let Some(not_served) = r.repos.iter().find(|x| !t.repos.contains(x))
        {
            return Err(format!(
                "[forge_install] repos: {not_served} is not a repository this installation serves"
            ));
        }
        r.clone_urls.retain(|repo, _| r.repos.contains(repo));
        if r.repos.is_empty() {
            return Err("[forge_install] serves no repositories".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        for repo in &r.repos {
            if !name_ok(repo) || !seen.insert(repo) {
                return Err(
                    "[forge_install] repos: a repository name is invalid or repeated".into(),
                );
            }
        }
        Ok(r)
    }

    /// The service's public URL (`ROOT_URL`): the profile's web base, else `url`.
    pub fn service_url(&self) -> &str {
        if self.public_url.is_empty() {
            &self.url
        } else {
            &self.public_url
        }
    }

    /// The API base this installation's checks use: the profile's, or `<url>/api/v1`.
    pub fn api_url(&self) -> String {
        if self.api_base.is_empty() {
            format!("{}/api/v1", self.url.trim_end_matches('/'))
        } else {
            self.api_base.trim_end_matches('/').to_string()
        }
    }

    /// The Git URL of `repo`: the profile's clone URL, else `<url>/<owner>/<repo>.git`.
    pub fn clone_url(&self, repo: &str) -> String {
        self.clone_urls.get(repo).cloned().unwrap_or_else(|| {
            format!(
                "{}/{}/{repo}.git",
                self.url.trim_end_matches('/'),
                self.owner()
            )
        })
    }

    /// The origins or prefixes Git credentials are keyed to: each served repository's clone URL
    /// without its `<owner>/<repo>.git` tail, in repository order, each once. Repositories on
    /// different hosts or prefixes each get their own.
    pub fn git_origins(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for repo in &self.repos {
            let clone = self.clone_url(repo);
            let tail = format!("/{}/{repo}.git", self.owner());
            let origin = clone
                .strip_suffix(&tail)
                .unwrap_or_else(|| clone.rsplit_once('/').map_or(&clone, |(a, _)| a))
                .trim_end_matches('/')
                .to_string();
            if !out.contains(&origin) {
                out.push(origin);
            }
        }
        out
    }

    /// The owner, once resolved.
    pub fn owner(&self) -> &str {
        self.owner.as_deref().unwrap_or_default()
    }

    /// The lander's user name, when users are configured.
    pub fn lander(&self) -> Option<&str> {
        self.users
            .iter()
            .find(|u| u.role == ForgeRole::Lander)
            .map(|u| u.name.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> ForgeInstall {
        toml::from_str(
            r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
url = "https://forge.example/forge"
owner = "fleet"
repos = ["one", "two"]
binary = "/usr/local/bin/forgejo"

[server]
listen = "127.0.0.1:3000"
run_user = "forgejo"
data_dir = "/var/lib/forgejo"
download_base = "https://dl.example/releases/download"
releases_url = "https://dl.example/api/releases"
admin_token_file = "/var/lib/forgejo/admin.token"
unit_dir = "/etc/systemd/system"

[[user]]
name = "lander"
role = "lander"
[[user]]
name = "bridge-a"
role = "bridge"
"#,
        )
        .unwrap()
    }

    #[test]
    fn a_complete_profile_validates() {
        let f = sample();
        f.validate().unwrap();
        let r = f
            .resolve(&InstallTarget {
                repos: vec!["one".into(), "two".into()],
                ..InstallTarget::default()
            })
            .unwrap();
        assert_eq!(r.owner(), "fleet");
        assert_eq!(f.lander(), Some("lander"));
        assert_eq!(f.main_branch, "main");
        assert_eq!(f.server.as_ref().unwrap().database, ForgeDatabase::Sqlite3);
    }

    #[test]
    fn the_target_fills_what_this_section_leaves_out_and_bounds_what_it_names() {
        let target = InstallTarget {
            owner: "inv-owner".into(),
            web_base: "https://forge.example/base".into(),
            repos: vec!["a".into(), "b".into()],
            bounded: true,
            ..InstallTarget::default()
        };
        let mut f = sample();
        f.owner = None;
        f.repos.clear();
        f.url.clear();
        f.profile = Some("local".into());
        let r = f.resolve(&target).unwrap();
        assert_eq!(
            (r.owner(), r.repos.as_slice(), r.url.as_str()),
            (
                "inv-owner",
                &["a".to_string(), "b".to_string()][..],
                "https://forge.example/base"
            )
        );
        // A subset of what the target serves may be named; anything else may not.
        f.repos = vec!["b".into()];
        assert_eq!(f.resolve(&target).unwrap().repos, vec!["b".to_string()]);
        f.repos = vec!["zzz".into()];
        assert!(f.resolve(&target).is_err());
        // With no named profile (the legacy inventory) an explicit list stands as given.
        let legacy = InstallTarget {
            bounded: false,
            ..target.clone()
        };
        f.repos = vec!["archive".into()];
        assert_eq!(
            f.resolve(&legacy).unwrap().repos,
            vec!["archive".to_string()]
        );
        // No owner, no address and no repositories anywhere are each an error.
        f.repos.clear();
        let none = InstallTarget::default();
        assert!(f.resolve(&none).is_err());
        let mut no_owner = target.clone();
        no_owner.owner.clear();
        assert!(f.resolve(&no_owner).unwrap_err().contains("no owner"));
        let mut no_url = target.clone();
        no_url.web_base.clear();
        assert!(
            f.resolve(&no_url)
                .unwrap_err()
                .contains("no usable address")
        );
        let mut no_repos = target.clone();
        no_repos.repos.clear();
        assert!(
            f.resolve(&no_repos)
                .unwrap_err()
                .contains("no repositories")
        );
        // This section's own address wins, and so does its owner where no profile is named; a
        // named profile's owner is the one the fleet uses, and a private owner that differs is
        // refused. The service's public URL stays the profile's web base.
        let mut own = sample();
        own.repos = vec!["a".into()];
        let r = own.resolve(&legacy).unwrap();
        assert_eq!(
            (r.owner(), r.url.as_str()),
            ("fleet", "https://forge.example/forge")
        );
        assert_eq!(r.service_url(), "https://forge.example/base");
        assert!(
            own.resolve(&target)
                .unwrap_err()
                .contains("differs from the selected profile")
        );
        // The profile's own owner may be restated.
        own.owner = Some("inv-owner".into());
        assert!(own.resolve(&target).is_ok());
        // A final owner that is not a name is refused wherever it came from.
        let mut odd = target.clone();
        odd.owner = "has space".into();
        let mut none = sample();
        none.owner = None;
        assert!(none.resolve(&odd).unwrap_err().contains("owner"));
    }

    #[test]
    fn the_profiles_routes_are_kept_apart_and_a_connection_override_replaces_them_all() {
        let mut target = InstallTarget {
            owner: "fleet".into(),
            web_base: "https://web.example/forge".into(),
            api_base: "https://api.example/v1".into(),
            clone_urls: [(
                "one".to_string(),
                "https://git.example/g/fleet/one.git".to_string(),
            )]
            .into(),
            repos: vec!["one".into()],
            bounded: true,
        };
        let mut f = sample();
        f.owner = None;
        f.repos.clear();
        f.url.clear();
        f.profile = Some("local".into());
        // No override: the web, API and Git routes are the profile's, each its own.
        let r = f.resolve(&target).unwrap();
        assert_eq!(r.service_url(), "https://web.example/forge");
        assert_eq!(r.api_url(), "https://api.example/v1");
        assert_eq!(r.clone_url("one"), "https://git.example/g/fleet/one.git");
        assert_eq!(r.git_origins(), vec!["https://git.example/g".to_string()]);
        // An override is where this host connects, and it replaces the API and Git routes with
        // its own; the public URL (ROOT_URL) is still the profile's.
        f.url = "http://127.0.0.1:3000".into();
        let r = f.resolve(&target).unwrap();
        assert_eq!(r.service_url(), "https://web.example/forge");
        assert_eq!(r.api_url(), "http://127.0.0.1:3000/api/v1");
        assert_eq!(r.clone_url("one"), "http://127.0.0.1:3000/fleet/one.git");
        // Repositories on other hosts or prefixes each have their own origin, once each.
        f.url.clear();
        target
            .clone_urls
            .insert("two".into(), "https://git2.example/g2/fleet/two.git".into());
        target.clone_urls.insert(
            "three".into(),
            "https://git.example/g/fleet/three.git".into(),
        );
        target.repos = vec!["one".into(), "two".into(), "three".into()];
        let r = f.resolve(&target).unwrap();
        assert_eq!(
            r.git_origins(),
            vec![
                "https://git.example/g".to_string(),
                "https://git2.example/g2".to_string()
            ]
        );
        target.repos = vec!["one".into()];
        // A clone URL for a repository this installation does not serve is dropped.
        f.url.clear();
        target
            .clone_urls
            .insert("zzz".into(), "https://git.example/g/fleet/zzz.git".into());
        assert!(!f.resolve(&target).unwrap().clone_urls.contains_key("zzz"));
    }

    #[test]
    fn versions_parse_with_a_prefix_and_a_build_suffix() {
        assert_eq!(parse_version("v15.0.12"), Some((15, 0, 12)));
        assert_eq!(parse_version("15.0.12+gitea-1.22.0"), Some((15, 0, 12)));
        assert_eq!(parse_version("15.0"), None);
        assert_eq!(parse_version("15.0.1.2"), None);
        assert_eq!(parse_version("x"), None);
    }

    #[test]
    fn invalid_profiles_are_refused() {
        let mut f = sample();
        f.version = "16.0.1".into();
        assert!(f.validate().unwrap_err().contains("lts_line"));
        let mut f = sample();
        f.url = "https://user:pw@forge.example".into();
        assert!(f.validate().unwrap_err().contains("url"));
        let mut f = sample();
        f.users.retain(|u| u.role != ForgeRole::Lander);
        assert!(f.validate().unwrap_err().contains("lander"));
        let mut f = sample();
        f.users.push(ForgeUser {
            name: "second".into(),
            role: ForgeRole::Lander,
        });
        assert!(f.validate().unwrap_err().contains("one lander"));
        let mut f = sample();
        f.repos.push("one".into());
        assert!(
            f.resolve(&InstallTarget {
                repos: vec!["two".into()],
                bounded: true,
                ..InstallTarget::default()
            })
            .unwrap_err()
            .contains("not a repository this installation serves")
        );
        let mut f = sample();
        f.server.as_mut().unwrap().bin_dir = Some("/var/lib/forgejo/bin".into());
        assert!(f.validate().unwrap_err().contains("bin_dir"));
        // The owner's token is handed over without following links: it lives under data_dir.
        let mut f = sample();
        f.server.as_mut().unwrap().admin_token_file = "/etc/forgejo/admin.token".into();
        assert!(f.validate().unwrap_err().contains("admin_token_file"));
        f.server.as_mut().unwrap().admin_token_file = "/var/lib/forgejo/../x".into();
        assert!(f.validate().unwrap_err().contains("admin_token_file"));
        let mut f = sample();
        f.main_branch = "release/*".into();
        assert!(f.validate().unwrap_err().contains("main_branch"));
        let mut f = sample();
        f.server = None;
        assert!(f.validate().unwrap_err().contains("users are provisioned"));
    }

    #[test]
    fn roles_round_trip_and_unknown_ones_are_refused() {
        for r in ForgeRole::ALL {
            assert_eq!(r.as_str().parse::<ForgeRole>().unwrap(), r);
        }
        assert!("root".parse::<ForgeRole>().is_err());
    }

    #[test]
    fn backup_profile_validates_and_expands_mirror_url() {
        let mut f = sample();
        f.backup = Some(ForgeBackup {
            mirror_url: "ssh://backup@second/srv/backup/{owner}/{repo}.git".into(),
            public_url: Some("ssh://git@public/{owner}/{repo}.git".into()),
            off_host_dir: "backup@second:/srv/dumps".into(),
            dump_dir: Some("/var/lib/forgejo/backup".into()),
            hub_store_dir: Some("/var/lib/hgl-ai/nats".into()),
            max_dump_age_secs: 7200,
        });
        f.validate().unwrap();
        let b = f.backup.as_ref().unwrap();
        assert_eq!(
            b.mirror_url_for("fleet", "hgl-ai"),
            "ssh://backup@second/srv/backup/fleet/hgl-ai.git"
        );
        assert_eq!(
            b.public_url_for("fleet", "hgl-ai").as_deref(),
            Some("ssh://git@public/fleet/hgl-ai.git")
        );
        assert_eq!(
            b.dump_dir_for(f.server.as_ref().unwrap()),
            std::path::PathBuf::from("/var/lib/forgejo/backup")
        );

        let mut bad = f.clone();
        bad.backup.as_mut().unwrap().mirror_url = "https://user:pw@second/{repo}.git".into();
        assert!(bad.validate().unwrap_err().contains("backup.mirror_url"));

        let mut bad = f.clone();
        bad.backup.as_mut().unwrap().public_url = Some("/srv/public/fixed.git".into());
        assert!(bad.validate().unwrap_err().contains("backup.public_url"));

        let mut bad = f.clone();
        bad.backup.as_mut().unwrap().mirror_url = "/srv/backup/fixed.git".into();
        assert!(bad.validate().unwrap_err().contains("backup.mirror_url"));

        let mut bad = f.clone();
        bad.backup.as_mut().unwrap().max_dump_age_secs = 0;
        assert!(
            bad.validate()
                .unwrap_err()
                .contains("backup.max_dump_age_secs")
        );
    }

    /// A configuration with the shared `[forge]` profiles (#847) and this install section.
    fn with_forge(install: &str, repos_tables: &str) -> crate::Config {
        let forge: crate::Forge = toml::from_str(&format!(
            r#"
default_profile = "public"

[profiles.public]
provider = "github"
owner = "someone"
web_base = "https://public.example"
api_base = "https://api.public.example"
clone_url = "https://public.example/{{owner}}/{{repo}}.git"

[profiles.local]
provider = "forgejo"
owner = "fleet"
web_base = "https://forge.example/forge"
api_base = "https://forge.example/forge/api/v1"
clone_url = "https://forge.example/forge/{{owner}}/{{repo}}.git"

{}
"#,
            repos_tables.replace("[forge.repos.", "[repos.")
        ))
        .unwrap();
        let install: ForgeInstall = toml::from_str(&format!(
            r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
binary = "/usr/local/bin/forgejo"
{install}
"#
        ))
        .unwrap();
        let mut c = crate::Config::new("h");
        c.github.repos = vec!["one".into(), "two".into(), "three".into()];
        c.forge = Some(forge);
        c.forge_install = Some(install);
        c
    }

    #[test]
    fn the_install_serves_the_profile_it_names_and_the_repositories_that_resolve_to_it() {
        let c = with_forge(
            "profile = \"local\"",
            "[repos.one]\nprofile = \"local\"\n[repos.three]\nprofile = \"local\"\n",
        );
        let r = c.resolve_forge_install().unwrap().unwrap();
        // The owner and the address are the profile's; the repositories are the ones it serves.
        assert_eq!(r.owner(), "fleet");
        assert_eq!(r.url, "https://forge.example/forge");
        assert_eq!(r.repos, vec!["one".to_string(), "three".to_string()]);
        // A subset may be named; a repository another profile serves may not.
        let c = with_forge(
            "profile = \"local\"\nrepos = [\"one\"]",
            "[repos.one]\nprofile = \"local\"\n",
        );
        assert_eq!(
            c.resolve_forge_install().unwrap().unwrap().repos,
            vec!["one".to_string()]
        );
        let c = with_forge(
            "profile = \"local\"\nrepos = [\"two\"]",
            "[repos.one]\nprofile = \"local\"\n",
        );
        assert!(c.resolve_forge_install().is_err());
        // An address of its own wins over the profile's web_base.
        let c = with_forge(
            "profile = \"local\"\nurl = \"http://127.0.0.1:3000\"",
            "[repos.one]\nprofile = \"local\"\n",
        );
        assert_eq!(
            c.resolve_forge_install().unwrap().unwrap().url,
            "http://127.0.0.1:3000"
        );
    }

    #[test]
    fn a_profile_that_cannot_be_the_installed_forge_is_refused() {
        // A GitHub profile is not something to install.
        let c = with_forge("profile = \"public\"", "");
        assert!(
            c.resolve_forge_install()
                .unwrap_err()
                .to_string()
                .contains("makes a Forgejo")
        );
        // A repository whose owner differs from the profile's: one installation, one owner.
        let c = with_forge(
            "profile = \"local\"",
            "[repos.one]\nprofile = \"local\"\nowner = \"other\"\n",
        );
        assert!(
            c.resolve_forge_install()
                .unwrap_err()
                .to_string()
                .contains("one installation serves one owner")
        );
        // An unknown profile; a profile where there is no [forge]; [forge] with no profile named.
        assert!(
            with_forge("profile = \"nope\"", "")
                .resolve_forge_install()
                .is_err()
        );
        let c = with_forge("url = \"https://forge.example\"", "");
        assert!(
            c.resolve_forge_install()
                .unwrap_err()
                .to_string()
                .contains("set forge_install.profile")
        );
        let mut legacy = with_forge("profile = \"local\"", "");
        legacy.forge = None;
        assert!(
            legacy
                .resolve_forge_install()
                .unwrap_err()
                .to_string()
                .contains("needs a [forge] table")
        );
    }

    #[test]
    fn with_no_forge_table_the_legacy_inventory_is_the_target() {
        let mut c = with_forge("url = \"https://forge.example\"", "");
        c.forge = None;
        c.github.owner = "legacy-owner".into();
        let r = c.resolve_forge_install().unwrap().unwrap();
        assert_eq!(r.owner(), "legacy-owner");
        assert_eq!(r.repos.len(), 3);
        assert_eq!(r.url, "https://forge.example");
        assert!(Config_has_none().resolve_forge_install().unwrap().is_none());
    }

    #[allow(non_snake_case)]
    fn Config_has_none() -> crate::Config {
        crate::Config::new("h")
    }
}
