//! `[forge]`: the internal forge the fleet works in (docs/design.md §12, FORGE-3 and
//! FORGE-4). Every name, address and path is configuration; nothing here names a product's
//! host, a repository owner or a user.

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
    /// Where the service unit is written.
    #[serde(default = "default_unit_dir")]
    pub unit_dir: String,
}

fn default_unit_dir() -> String {
    "/etc/systemd/system".into()
}

/// `[forge]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Forge {
    /// The product's name, for messages and the service unit (kept in configuration:
    /// the product is the owner's decision, design §12.10 A).
    pub product: String,
    /// The LTS line's major version, such as `15`.
    pub lts_line: String,
    /// The installed version, such as `15.0.12`.
    pub version: String,
    /// The forge's base URL, as clients and the service's own links see it.
    pub url: String,
    /// The account that owns the fleet's repositories.
    pub owner: String,
    pub repos: Vec<String>,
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

impl Forge {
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
        if !plain_url(&self.url) {
            return bad(
                "url",
                "expected http(s)://host[:port][/path] with no credentials",
            );
        }
        if !name_ok(&self.owner) {
            return bad("owner", "use [a-z0-9._-]");
        }
        if self.repos.is_empty() {
            return bad("repos", "name at least one repository");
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
            if !plain_url(&s.download_base) || !plain_url(&s.releases_url) {
                return bad(
                    "server",
                    "download_base and releases_url must be plain URLs",
                );
            }
            if s.admin_token_file.trim().is_empty() {
                return bad("server.admin_token_file", "name the owner's token file");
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
        if let Some(c) = &self.credential
            && (!name_ok(&c.user) || c.file.trim().is_empty())
        {
            return bad("credential", "a user and a token file are required");
        }
        Ok(())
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

    fn sample() -> Forge {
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
        assert_eq!(f.lander(), Some("lander"));
        assert_eq!(f.main_branch, "main");
        assert_eq!(f.server.as_ref().unwrap().database, ForgeDatabase::Sqlite3);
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
        assert!(f.validate().unwrap_err().contains("repos"));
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
}
