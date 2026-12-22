//! Named forge profiles, per-repository resolution and declarative inventory under `[forge]`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::{Config, ConfigError, Github, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForgeProvider {
    Github,
    Forgejo,
}

impl ForgeProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Github => "github",
            Self::Forgejo => "forgejo",
        }
    }

    /// Whether this provider is GitHub. Config names the provider (CRATE-1); callers that map
    /// it onto their own types ask here instead of branching on the variants (FORGE-2).
    pub fn is_github(self) -> bool {
        self == Self::Github
    }

    /// The provider's name in a message.
    pub fn display_name(self) -> &'static str {
        match self {
            Self::Github => "GitHub",
            Self::Forgejo => "Forgejo",
        }
    }
}

/// One credential-free destination under `[forge.profiles.<id>]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeProfile {
    pub provider: ForgeProvider,
    pub owner: String,
    /// Empty disables public links. API and clone settings remain server-side.
    pub web_base: String,
    pub api_base: String,
    /// Clone URL template; `{owner}` and `{repo}` are replaced during repo resolution.
    pub clone_url: String,
}

impl ForgeProfile {
    fn validate(&self, field: &str) -> std::result::Result<(), String> {
        validate_owner(&format!("{field}.owner"), &self.owner)?;
        if !self.web_base.is_empty() {
            validate_http_base(&format!("{field}.web_base"), &self.web_base)?;
        }
        validate_http_base(&format!("{field}.api_base"), &self.api_base)?;
        validate_clone_template(&format!("{field}.clone_url"), &self.clone_url)
    }

    fn resolved(&self, id: &str) -> ResolvedProfile {
        ResolvedProfile {
            profile_id: id.into(),
            provider: self.provider,
            owner: self.owner.clone(),
            web_base: normalize_base(&self.web_base),
            api_base: normalize_base(&self.api_base),
            clone_url: self.clone_url.clone(),
            legacy_github: false,
        }
    }
}

fn validate_owner(field: &str, value: &str) -> std::result::Result<(), String> {
    let safe = !value.is_empty()
        && value != "."
        && value != ".."
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if safe {
        Ok(())
    } else {
        Err(format!(
            "{field} must be one non-empty ASCII alphanumeric path segment using only '-', '_' or '.'"
        ))
    }
}

fn validate_http_base(field: &str, value: &str) -> std::result::Result<(), String> {
    if value.chars().any(|c| c.is_control() || c.is_whitespace())
        || normalize_base(value).is_empty()
    {
        return Err(format!(
            "{field} must be a non-empty normalized URL root without whitespace or control characters"
        ));
    }
    let url =
        url::Url::parse(value).map_err(|_| format!("{field} must be an absolute HTTP(S) URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(format!(
            "{field} must be an HTTP(S) URL with a host and no userinfo, query or fragment"
        ));
    }
    Ok(())
}

fn validate_clone_template(field: &str, value: &str) -> std::result::Result<(), String> {
    if value.trim().is_empty() || value.trim() != value || value.chars().any(char::is_control) {
        return Err(format!(
            "{field} must be non-empty, without surrounding whitespace or control characters"
        ));
    }
    let lower = value.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        validate_http_base(field, value)?;
    } else if let Ok(url) = url::Url::parse(value)
        && url.password().is_some()
    {
        return Err(format!("{field} must not contain a password"));
    }
    Ok(())
}

/// Optional repository-specific selection under `[forge.repos.<repo>]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ForgeRepoOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

/// The access a team has on each repository that names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForgeTeamPermission {
    Read,
    Write,
    Admin,
}

/// A team under `[forge.teams.<name>]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeTeam {
    pub permission: ForgeTeamPermission,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub members: Vec<String>,
}

/// A reusable repository label under `[forge.labels.<name>]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeLabel {
    /// Six hexadecimal digits with a leading `#`.
    pub color: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
}

/// A webhook under `[forge.webhooks.<name>]`. Delivery is provisioned separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeWebhook {
    pub url: String,
    pub events: Vec<String>,
    /// A mode-0600 file containing the shared secret, never the secret itself.
    pub secret_file: String,
}

/// The `main` protection of one repository.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ForgeProtection {
    /// Forge users who may push `main` beside the lander. They get no right to merge.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub push_users: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub merge_users: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub merge_teams: Vec<String>,
    /// Names from `forge.statuses` that a merge needs.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub required_statuses: Vec<String>,
    /// Refuse to merge a branch that is behind `main`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub require_up_to_date: bool,
    #[serde(skip_serializing_if = "is_zero")]
    pub required_approvals: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// One repository under `[forge.repositories.<name>]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ForgeRepository {
    /// Create a repository that does not exist yet. Mutually exclusive with `adopt`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub make: bool,
    /// Manage a repository that already exists. Mutually exclusive with `make`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub adopt: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub teams: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub webhooks: Vec<String>,
    pub protection: ForgeProtection,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Forge {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    /// Status contexts that repository protections may require.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub statuses: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub profiles: BTreeMap<String, ForgeProfile>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub repos: BTreeMap<String, ForgeRepoOverride>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub repositories: BTreeMap<String, ForgeRepository>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub teams: BTreeMap<String, ForgeTeam>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, ForgeLabel>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub webhooks: BTreeMap<String, ForgeWebhook>,
}

/// A named destination with its clone URL still in template form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProfile {
    pub profile_id: String,
    pub provider: ForgeProvider,
    pub owner: String,
    pub web_base: String,
    pub api_base: String,
    pub clone_url: String,
    /// A legacy-only result leaves `api_base` empty so the provider retains its old default.
    pub legacy_github: bool,
}

impl ResolvedProfile {
    pub fn clone_url_for(&self, repo: &str) -> String {
        render_clone_url(&self.clone_url, &self.owner, repo)
    }

    fn for_repo(&self, repo: &str, owner_override: Option<&str>) -> ResolvedRepo {
        let owner = owner_override.unwrap_or(&self.owner);
        ResolvedRepo {
            repo: repo.into(),
            profile_id: self.profile_id.clone(),
            provider: self.provider,
            owner: owner.into(),
            web_base: self.web_base.clone(),
            api_base: self.api_base.clone(),
            clone_url: render_clone_url(&self.clone_url, owner, repo),
            legacy_github: self.legacy_github,
        }
    }
}

/// One repository's fully resolved, credential-free forge settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRepo {
    pub repo: String,
    pub profile_id: String,
    pub provider: ForgeProvider,
    pub owner: String,
    pub web_base: String,
    pub api_base: String,
    pub clone_url: String,
    pub legacy_github: bool,
}

fn validate_name(field: &str, value: &str) -> std::result::Result<(), String> {
    if value.is_empty() || value.trim() != value || value.chars().any(char::is_control) {
        return Err(format!(
            "{field} must be non-empty without surrounding whitespace or control characters"
        ));
    }
    Ok(())
}

fn validate_names(field: &str, values: &[String]) -> std::result::Result<(), String> {
    let mut seen = BTreeSet::new();
    for value in values {
        validate_name(field, value)?;
        if !seen.insert(value) {
            return Err(format!("{field}: duplicate name {value:?}"));
        }
    }
    Ok(())
}

fn validate_reference(
    field: &str,
    name: &str,
    known: bool,
    kind: &str,
) -> std::result::Result<(), String> {
    if known {
        Ok(())
    } else {
        Err(format!("{field}: unknown {kind} {name:?}"))
    }
}

impl ForgeTeam {
    fn validate(&self, field: &str) -> std::result::Result<(), String> {
        validate_names(&format!("{field}.members"), &self.members)
    }
}

fn validate_scoped_label<T>(
    field: &str,
    prefix: &str,
    expected_prefix: &str,
    value: &str,
    all: &[T],
    wildcard: T,
    as_str: fn(T) -> &'static str,
) -> std::result::Result<(), String>
where
    T: std::str::FromStr + Copy + PartialEq,
{
    if prefix != expected_prefix {
        return Err(format!(
            "{field}: {expected_prefix} label prefix must be lowercase \"{expected_prefix}:\""
        ));
    }
    let allowed = || {
        all.iter()
            .copied()
            .filter(|v| *v != wildcard)
            .map(as_str)
            .collect::<Vec<_>>()
            .join(", ")
    };
    match value.parse::<T>() {
        Ok(v) if v == wildcard => Err(format!(
            "{field}: {expected_prefix} label cannot use capability wildcard \"any\" (expected one of {})",
            allowed()
        )),
        Ok(_) => Ok(()),
        Err(_) => Err(format!(
            "{field}: unknown {expected_prefix} {value:?} (expected one of {})",
            allowed()
        )),
    }
}

fn validate_label_name(field: &str, name: &str) -> std::result::Result<(), String> {
    let Some((prefix, value)) = name.split_once(':') else {
        return Ok(());
    };
    if prefix.eq_ignore_ascii_case("complexity") {
        validate_scoped_label(
            field,
            prefix,
            "complexity",
            value,
            hgl_ai_proto::Complexity::ALL,
            hgl_ai_proto::Complexity::Any,
            hgl_ai_proto::Complexity::as_str,
        )
    } else if prefix.eq_ignore_ascii_case("risk") {
        validate_scoped_label(
            field,
            prefix,
            "risk",
            value,
            hgl_ai_proto::Risk::ALL,
            hgl_ai_proto::Risk::Any,
            hgl_ai_proto::Risk::as_str,
        )
    } else {
        Ok(())
    }
}

impl ForgeLabel {
    fn validate(&self, field: &str) -> std::result::Result<(), String> {
        let valid = self
            .color
            .strip_prefix('#')
            .is_some_and(|hex| hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()));
        if valid {
            Ok(())
        } else {
            Err(format!(
                "{field}.color must be six hexadecimal digits with a leading '#'"
            ))
        }
    }
}

impl ForgeWebhook {
    fn validate(&self, field: &str) -> std::result::Result<(), String> {
        validate_http_base(&format!("{field}.url"), &self.url)?;
        if self.events.is_empty() {
            return Err(format!("{field}.events must name at least one event"));
        }
        validate_names(&format!("{field}.events"), &self.events)?;
        validate_name(&format!("{field}.secret_file"), &self.secret_file)
    }
}

impl ForgeProtection {
    fn validate(
        &self,
        field: &str,
        statuses: &[String],
        teams: &BTreeMap<String, ForgeTeam>,
    ) -> std::result::Result<(), String> {
        validate_names(&format!("{field}.push_users"), &self.push_users)?;
        validate_names(&format!("{field}.merge_users"), &self.merge_users)?;
        validate_names(&format!("{field}.merge_teams"), &self.merge_teams)?;
        validate_names(
            &format!("{field}.required_statuses"),
            &self.required_statuses,
        )?;
        for team in &self.merge_teams {
            validate_reference(
                &format!("{field}.merge_teams"),
                team,
                teams.contains_key(team),
                "team",
            )?;
        }
        for status in &self.required_statuses {
            validate_reference(
                &format!("{field}.required_statuses"),
                status,
                statuses.contains(status),
                "status",
            )?;
        }
        Ok(())
    }
}

impl ForgeRepository {
    fn validate(&self, field: &str, forge: &Forge) -> std::result::Result<(), String> {
        match (self.make, self.adopt) {
            (true, true) => {
                return Err(format!(
                    "{field}.make: make and adopt are mutually exclusive"
                ));
            }
            (false, false) => {
                return Err(format!(
                    "{field}.make: exactly one of make or adopt must be true"
                ));
            }
            _ => {}
        }
        validate_names(&format!("{field}.teams"), &self.teams)?;
        validate_names(&format!("{field}.labels"), &self.labels)?;
        validate_names(&format!("{field}.webhooks"), &self.webhooks)?;
        for team in &self.teams {
            validate_reference(
                &format!("{field}.teams"),
                team,
                forge.teams.contains_key(team),
                "team",
            )?;
        }
        for label in &self.labels {
            validate_reference(
                &format!("{field}.labels"),
                label,
                forge.labels.contains_key(label),
                "label",
            )?;
        }
        for webhook in &self.webhooks {
            validate_reference(
                &format!("{field}.webhooks"),
                webhook,
                forge.webhooks.contains_key(webhook),
                "webhook",
            )?;
        }
        self.protection.validate(
            &format!("{field}.protection"),
            &forge.statuses,
            &forge.teams,
        )
    }
}

impl Forge {
    pub fn validate(&self) -> std::result::Result<(), String> {
        validate_names("forge.statuses", &self.statuses)?;
        for (name, team) in &self.teams {
            let field = format!("forge.teams.{name}");
            validate_name(&field, name)?;
            team.validate(&field)?;
        }
        for (name, label) in &self.labels {
            let field = format!("forge.labels.{name}");
            validate_name(&field, name)?;
            validate_label_name(&field, name)?;
            label.validate(&field)?;
        }
        for (name, webhook) in &self.webhooks {
            let field = format!("forge.webhooks.{name}");
            validate_name(&field, name)?;
            webhook.validate(&field)?;
        }
        for (name, repository) in &self.repositories {
            let field = format!("forge.repositories.{name}");
            if name.is_empty()
                || matches!(name.as_str(), "." | "..")
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
            {
                return Err(format!(
                    "{field}: repository names use lowercase ASCII letters, digits, '.', '_' or '-'"
                ));
            }
            repository.validate(&field, self)?;
        }
        for (id, profile) in &self.profiles {
            if id.trim().is_empty() || id.trim() != id || id.chars().any(char::is_control) {
                return Err(
                    "forge.profiles: profile id must be non-empty without control characters"
                        .into(),
                );
            }
            profile.validate(&format!("forge.profiles.{id}"))?;
        }
        if let Some(id) = &self.default_profile
            && (id.trim().is_empty() || !self.profiles.contains_key(id))
        {
            return Err(format!(
                "forge.default_profile references unknown profile {id:?}"
            ));
        }
        for (repo, override_) in &self.repos {
            if repo.is_empty() || repo.chars().any(char::is_uppercase) {
                return Err("forge.repos: repository names must be lower case".into());
            }
            let field = format!("forge.repos.{repo}");
            if let Some(id) = &override_.profile
                && (id.trim().is_empty() || id.trim() != id || id.chars().any(char::is_control))
            {
                return Err(format!(
                    "{field}.profile must be non-empty without surrounding whitespace or control characters"
                ));
            }
            if let Some(owner) = &override_.owner {
                validate_owner(&format!("{field}.owner"), owner)?;
            }
            if let Some(id) = &override_.profile
                && !self.profiles.contains_key(id)
            {
                return Err(format!("{field}.profile references unknown profile {id:?}"));
            }
        }
        Ok(())
    }

    pub fn resolve_profile(&self, id: &str) -> std::result::Result<ResolvedProfile, String> {
        self.profiles
            .get(id)
            .map(|profile| profile.resolved(id))
            .ok_or_else(|| format!("unknown forge profile {id:?}"))
    }

    pub fn resolve_repo(&self, repo: &str) -> std::result::Result<ResolvedRepo, String> {
        let key = hgl_ai_proto::repo_key(repo);
        let override_ = self.repos.get(&key);
        let id = override_
            .and_then(|o| o.profile.as_deref())
            .or(self.default_profile.as_deref())
            .ok_or_else(|| {
                format!(
                    "no forge profile configured for repository {key:?}; set forge.default_profile or forge.repos.{key}.profile"
                )
            })?;
        Ok(self
            .resolve_profile(id)?
            .for_repo(&key, override_.and_then(|o| o.owner.as_deref())))
    }
}

impl Config {
    /// Resolve a named destination, independently of the working-repository default.
    pub fn resolve_forge_profile(&self, id: &str) -> Result<ResolvedProfile> {
        let forge = self.forge.as_ref().ok_or_else(|| {
            ConfigError::Invalid("a named forge profile requires a [forge] table".into())
        })?;
        self.validate_legacy_forge_migration()?;
        forge.resolve_profile(id).map_err(ConfigError::Invalid)
    }

    /// Resolve one member of the configured fleet inventory.
    pub fn resolve_forge_repo(&self, repo: &str) -> Result<ResolvedRepo> {
        let key = hgl_ai_proto::repo_key(repo);
        if !self.github.repos.contains(&key) {
            return Err(ConfigError::Invalid(format!(
                "forge.repos.{key}: repository is not in github.repos"
            )));
        }
        match &self.forge {
            Some(forge) => {
                self.validate_legacy_forge_migration()?;
                forge.resolve_repo(&key).map_err(ConfigError::Invalid)
            }
            None => legacy_profile(&self.github)
                .map(|profile| profile.for_repo(&key, None))
                .map_err(ConfigError::Invalid),
        }
    }

    pub fn resolve_forge_repos(&self) -> Result<BTreeMap<String, ResolvedRepo>> {
        self.github
            .repos
            .iter()
            .map(|repo| Ok((repo.clone(), self.resolve_forge_repo(repo)?)))
            .collect()
    }

    pub(crate) fn validate_forge(&self) -> Result<()> {
        self.validate_profile_tokens()?;
        let Some(forge) = &self.forge else {
            legacy_profile(&self.github).map_err(ConfigError::Invalid)?;
            return Ok(());
        };
        let tap = &self.github.tap.repo;
        if forge.repositories.contains_key(tap) {
            return Err(ConfigError::Invalid(format!(
                "forge.repositories.{tap}: the tap is a publication target only"
            )));
        }
        forge.validate().map_err(ConfigError::Invalid)?;
        for (repo, repository) in &forge.repositories {
            if self
                .github
                .gate
                .get(repo)
                .is_some_and(|gate| gate.owner_bar)
                && repository.protection.required_approvals == 0
            {
                return Err(ConfigError::Invalid(format!(
                    "forge.repositories.{repo}.protection.required_approvals: github.gate.{repo}.owner_bar requires at least one approval"
                )));
            }
        }
        for repo in forge.repos.keys() {
            if !self.github.repos.contains(repo) {
                return Err(ConfigError::Invalid(format!(
                    "forge.repos.{repo}: repository is not in github.repos"
                )));
            }
        }
        self.validate_legacy_forge_migration()?;
        self.resolve_forge_repos().map(|_| ())
    }

    /// `[github.profile_tokens]`: each key names a forge profile, each value a file path.
    fn validate_profile_tokens(&self) -> Result<()> {
        for (id, file) in &self.github.profile_tokens {
            if !self
                .forge
                .as_ref()
                .is_some_and(|f| f.profiles.contains_key(id))
            {
                return Err(ConfigError::Invalid(format!(
                    "github.profile_tokens.{id} references unknown forge profile {id:?}"
                )));
            }
            if file.trim().is_empty() || file.chars().any(char::is_control) {
                return Err(ConfigError::Invalid(format!(
                    "github.profile_tokens.{id}: token file path must be non-empty without control characters"
                )));
            }
        }
        Ok(())
    }

    /// The token file of the profile serving `resolved`: its `[github.profile_tokens]`
    /// entry, else `[github] token_file` for a GitHub profile. A Forgejo profile is never
    /// given the GitHub token (hgl-ai#1220).
    pub fn profile_token_file(&self, resolved: &ResolvedRepo) -> Option<&str> {
        if let Some(file) = self.github.profile_tokens.get(&resolved.profile_id) {
            return Some(file);
        }
        match resolved.provider {
            ForgeProvider::Github => self.github.token_file.as_deref(),
            ForgeProvider::Forgejo => None,
        }
    }

    fn validate_legacy_forge_migration(&self) -> Result<()> {
        let Some(forge) = &self.forge else {
            return Ok(());
        };
        let owner_explicit =
            self.github.legacy_presence.owner || self.github.owner != crate::default_legacy_owner();
        let clone_explicit = self.github.legacy_presence.clone_url
            || self.github.clone_url != crate::default_clone_url();
        let web_explicit = self.github.legacy_presence.web_url || !self.github.web_url.is_empty();
        if !owner_explicit && !clone_explicit && !web_explicit {
            return Ok(());
        }
        let selections: Vec<Option<&str>> = if self.github.repos.is_empty() {
            if forge.default_profile.is_some() {
                vec![None]
            } else {
                Vec::new()
            }
        } else {
            self.github
                .repos
                .iter()
                .map(|repo| Some(repo.as_str()))
                .collect()
        };
        for selection in selections {
            let override_ = selection.and_then(|repo| forge.repos.get(repo));
            let id = override_
                .and_then(|o| o.profile.as_deref())
                .or(forge.default_profile.as_deref())
                .ok_or_else(|| {
                    let repo = selection.expect("a missing default has no empty-inventory selection");
                    ConfigError::Invalid(format!(
                        "no forge profile configured for repository {repo:?}; set forge.default_profile or forge.repos.{repo}.profile"
                    ))
                })?;
            let profile = forge
                .profiles
                .get(id)
                .ok_or_else(|| ConfigError::Invalid(format!("unknown forge profile {id:?}")))?;
            if owner_explicit {
                let (owner, new_key) = match (selection, override_.and_then(|o| o.owner.as_deref()))
                {
                    (Some(repo), Some(owner)) => (owner, format!("forge.repos.{repo}.owner")),
                    _ => (profile.owner.as_str(), format!("forge.profiles.{id}.owner")),
                };
                if self.github.owner != owner {
                    return Err(ConfigError::Invalid(format!(
                        "conflicting forge settings: github.owner and {new_key}"
                    )));
                }
            }
            if clone_explicit && self.github.clone_url != profile.clone_url {
                return Err(ConfigError::Invalid(format!(
                    "conflicting forge settings: github.clone_url and forge.profiles.{id}.clone_url"
                )));
            }
            if web_explicit
                && normalize_base(&self.github.web_url) != normalize_base(&profile.web_base)
            {
                return Err(ConfigError::Invalid(format!(
                    "conflicting forge settings: github.web_url and forge.profiles.{id}.web_base"
                )));
            }
        }
        Ok(())
    }
}

fn legacy_profile(github: &Github) -> std::result::Result<ResolvedProfile, String> {
    if github.owner.trim().is_empty() {
        return Err("github.owner must be non-empty or supplied by [forge]".into());
    }
    if github.clone_url.trim().is_empty() {
        return Err("github.clone_url must be non-empty or supplied by [forge]".into());
    }
    Ok(ResolvedProfile {
        profile_id: "legacy".into(),
        provider: ForgeProvider::Github,
        owner: github.owner.clone(),
        web_base: normalize_base(&github.web_url),
        api_base: String::new(),
        clone_url: github.clone_url.clone(),
        legacy_github: true,
    })
}

fn normalize_base(value: &str) -> String {
    value.trim_end_matches('/').into()
}

pub fn render_clone_url(template: &str, owner: &str, repo: &str) -> String {
    template.replace("{owner}", owner).replace("{repo}", repo)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIXED: &str = r#"
host = "test"
[github]
repos = ["alpha", "beta"]
branch_prefix = ""
wrapper = "w"
[forge]
default_profile = "internal"
[forge.profiles.internal]
provider = "forgejo"
owner = "fork-owner"
web_base = "https://forge.example.test/root"
api_base = "https://forge.example.test/root/api/v1"
clone_url = "https://forge.example.test/root/{owner}/{repo}.git"
[forge.profiles.partner]
provider = "github"
owner = "partner-owner"
web_base = "https://ghe.example.test/git"
api_base = "https://ghe.example.test/git/api/v3"
clone_url = "https://ghe.example.test/git/{owner}/{repo}.git"
[forge.profiles.public]
provider = "github"
owner = "release-owner"
web_base = "https://public.example.test/releases"
api_base = "https://public.example.test/releases/api/v3"
clone_url = "https://public.example.test/releases/{owner}/{repo}.git"
[forge.repos.beta]
profile = "partner"
owner = "beta-owner"
"#;

    const LOOPBACK: &str = r##"
host = "loopback"
[forge]
default_profile = "local"
statuses = ["linux", "gate"]
[forge.profiles.local]
provider = "forgejo"
owner = "acme"
web_base = "http://127.0.0.1:3000"
api_base = "http://127.0.0.1:3000/api/v1"
clone_url = "http://127.0.0.1:3000/{owner}/{repo}.git"
[forge.teams.maintainers]
permission = "admin"
members = ["owner"]
[forge.labels.ready]
color = "#0e8a16"
description = "Ready to take"
[forge.webhooks.adaptor]
url = "http://127.0.0.1:8080/events"
events = ["push", "pull_request"]
secret_file = "~/.config/hgl-ai/loopback.secret"
[forge.repositories.demo]
make = true
teams = ["maintainers"]
labels = ["ready"]
webhooks = ["adaptor"]
[forge.repositories.demo.protection]
push_users = ["second-lander"]
merge_users = ["lander"]
merge_teams = ["maintainers"]
required_statuses = ["linux", "gate"]
require_up_to_date = true
required_approvals = 1
"##;

    #[test]
    fn declarative_inventory_parses_the_fleet_example_and_a_fresh_loopback() {
        let fleet: Config = toml::from_str(&format!(
            "host = \"example\"\n{}",
            include_str!("../../../examples/hgl-github.toml")
        ))
        .unwrap();
        fleet.validate().unwrap();
        let forge = fleet.forge.as_ref().unwrap();
        assert_eq!(forge.repositories.len(), 10);
        assert!(!forge.repositories.contains_key(&fleet.github.tap.repo));
        assert!(forge.repositories.values().all(|repo| repo.adopt));
        assert_eq!(
            forge.repositories["hgl_spec"].protection.required_approvals,
            1
        );
        let expected_class_labels = [
            "complexity:simple",
            "complexity:standard",
            "complexity:complex",
            "risk:low",
            "risk:ordinary",
            "risk:sensitive",
        ];
        for label in expected_class_labels {
            assert!(
                forge.labels.contains_key(label),
                "missing [forge.labels.{label:?}] in examples/hgl-github.toml"
            );
        }
        for (repo_name, repo) in &forge.repositories {
            for label in expected_class_labels {
                assert!(
                    repo.labels.iter().any(|l| l == label),
                    "repo {repo_name} missing {label:?} in examples/hgl-github.toml"
                );
            }
        }

        let loopback: Config = toml::from_str(LOOPBACK).unwrap();
        loopback.validate().unwrap();
        let repository = &loopback.forge.as_ref().unwrap().repositories["demo"];
        assert!(repository.make && !repository.adopt);
        assert_eq!(repository.protection.required_statuses, ["linux", "gate"]);
        assert_eq!(repository.protection.push_users, ["second-lander"]);
        let saved = loopback.to_toml().unwrap();
        let reloaded: Config = toml::from_str(&saved).unwrap();
        reloaded.validate().unwrap();
        assert_eq!(reloaded.forge, loopback.forge);
    }

    #[test]
    fn protection_rejects_an_unknown_status_with_the_field_named() {
        let mut cfg: Config = toml::from_str(LOOPBACK).unwrap();
        cfg.forge
            .as_mut()
            .unwrap()
            .repositories
            .get_mut("demo")
            .unwrap()
            .protection
            .required_statuses[0] = "missing".into();
        let error = cfg.validate().unwrap_err().to_string();
        assert!(
            error.contains("forge.repositories.demo.protection.required_statuses"),
            "{error}"
        );
        assert!(error.contains("unknown status \"missing\""), "{error}");
    }

    #[test]
    fn push_users_are_empty_by_default_and_refuse_a_repeated_or_blank_name() {
        assert!(ForgeProtection::default().push_users.is_empty());
        for names in [["extra", "extra"], ["extra", ""]] {
            let mut cfg: Config = toml::from_str(LOOPBACK).unwrap();
            let forge = cfg.forge.as_mut().unwrap();
            let demo = forge.repositories.get_mut("demo").unwrap();
            demo.protection.push_users = names.map(String::from).to_vec();
            let error = cfg.validate().unwrap_err().to_string();
            assert!(
                error.contains("forge.repositories.demo.protection.push_users"),
                "{error}"
            );
        }
    }

    #[test]
    fn repository_origin_and_inventory_references_are_unambiguous() {
        let mut cfg: Config = toml::from_str(LOOPBACK).unwrap();
        let repository = cfg
            .forge
            .as_mut()
            .unwrap()
            .repositories
            .get_mut("demo")
            .unwrap();
        repository.adopt = true;
        let error = cfg.validate().unwrap_err().to_string();
        assert!(error.contains("forge.repositories.demo.make"), "{error}");
        assert!(error.contains("mutually exclusive"), "{error}");

        let repository = cfg
            .forge
            .as_mut()
            .unwrap()
            .repositories
            .get_mut("demo")
            .unwrap();
        repository.make = false;
        repository.adopt = false;
        assert!(cfg.validate().is_err());

        let mut cfg: Config = toml::from_str(LOOPBACK).unwrap();
        cfg.forge
            .as_mut()
            .unwrap()
            .repositories
            .get_mut("demo")
            .unwrap()
            .labels[0] = "missing".into();
        let error = cfg.validate().unwrap_err().to_string();
        assert!(error.contains("forge.repositories.demo.labels"), "{error}");
        assert!(error.contains("unknown label"), "{error}");
    }

    #[test]
    fn complexity_and_risk_labels_must_match_capability_enums() {
        let cfg: Config = toml::from_str(LOOPBACK).unwrap();
        let valid_label = ForgeLabel {
            color: "#0e8a16".into(),
            description: String::new(),
        };
        for good in [
            "complexity:simple",
            "complexity:standard",
            "complexity:complex",
            "risk:low",
            "risk:ordinary",
            "risk:sensitive",
            "ready",
            "risk-high",
        ] {
            let mut candidate = cfg.clone();
            candidate
                .forge
                .as_mut()
                .unwrap()
                .labels
                .insert(good.into(), valid_label.clone());
            candidate
                .validate()
                .unwrap_or_else(|e| panic!("expected {good:?} to validate: {e}"));
        }

        for (bad, needle) in [
            ("complexity:huge", "unknown complexity"),
            ("complexity:", "unknown complexity"),
            ("complexity:any", "cannot use capability wildcard"),
            ("Complexity:simple", "must be lowercase"),
            ("risk:low-risk", "unknown risk"),
            ("risk:high", "unknown risk"),
            ("risk:", "unknown risk"),
            ("risk:any", "cannot use capability wildcard"),
            ("Risk:low", "must be lowercase"),
        ] {
            let mut candidate = cfg.clone();
            candidate
                .forge
                .as_mut()
                .unwrap()
                .labels
                .insert(bad.into(), valid_label.clone());
            let error = candidate
                .validate()
                .expect_err(&format!("expected {bad:?} to be rejected"))
                .to_string();
            assert!(error.contains(&format!("forge.labels.{bad}")), "{error}");
            assert!(error.contains(needle), "{bad:?}: {error}");
        }
        cfg.validate().unwrap();
    }

    #[test]
    fn owner_bar_repository_protection_requires_an_approval() {
        let mut cfg: Config = toml::from_str(&format!(
            "host = \"example\"\n{}",
            include_str!("../../../examples/hgl-github.toml")
        ))
        .unwrap();
        cfg.forge
            .as_mut()
            .unwrap()
            .repositories
            .get_mut("hgl_spec")
            .unwrap()
            .protection
            .required_approvals = 0;
        let error = cfg.validate().unwrap_err().to_string();
        assert!(
            error.contains("forge.repositories.hgl_spec.protection.required_approvals"),
            "{error}"
        );
        assert!(error.contains("owner_bar"), "{error}");
    }

    #[test]
    fn two_repositories_and_release_destination_resolve_independently() {
        let cfg: Config = toml::from_str(MIXED).unwrap();
        cfg.validate().unwrap();
        let alpha = cfg.resolve_forge_repo("alpha").unwrap();
        assert_eq!(alpha.provider, ForgeProvider::Forgejo);
        assert_eq!(alpha.owner, "fork-owner");
        assert_eq!(alpha.web_base, "https://forge.example.test/root");
        assert_eq!(alpha.api_base, "https://forge.example.test/root/api/v1");
        assert_eq!(
            alpha.clone_url,
            "https://forge.example.test/root/fork-owner/alpha.git"
        );
        let beta = cfg.resolve_forge_repo("beta").unwrap();
        assert_eq!(beta.provider, ForgeProvider::Github);
        assert_eq!(beta.owner, "beta-owner");
        assert_eq!(beta.api_base, "https://ghe.example.test/git/api/v3");
        assert_eq!(
            beta.clone_url,
            "https://ghe.example.test/git/beta-owner/beta.git"
        );
        let public = cfg.resolve_forge_profile("public").unwrap();
        assert_eq!(public.owner, "release-owner");
        assert_eq!(public.web_base, "https://public.example.test/releases");
        assert_eq!(
            public.clone_url_for("alpha"),
            "https://public.example.test/releases/release-owner/alpha.git"
        );
        assert_ne!(public.profile_id, alpha.profile_id);
        assert_eq!(cfg.resolve_forge_repos().unwrap().len(), 2);
    }

    #[test]
    fn explicit_legacy_values_survive_without_a_forge_table() {
        let cfg: Config = toml::from_str(
            r#"
host = "test"
[github]
owner = "legacy-owner"
repos = ["alpha"]
branch_prefix = ""
wrapper = "w"
clone_url = "ssh://git@legacy.example.test/{owner}/{repo}.git"
web_url = "https://legacy.example.test/root/"
"#,
        )
        .unwrap();
        cfg.validate().unwrap();
        let resolved = cfg.resolve_forge_repo("alpha").unwrap();
        assert!(resolved.legacy_github);
        assert_eq!(resolved.owner, "legacy-owner");
        assert_eq!(resolved.web_base, "https://legacy.example.test/root");
        assert_eq!(resolved.api_base, "");
        assert_eq!(
            resolved.clone_url,
            "ssh://git@legacy.example.test/legacy-owner/alpha.git"
        );
    }

    #[test]
    fn omitted_legacy_keys_keep_legacy_clone_and_owner_defaults() {
        let cfg: Config = toml::from_str(
            r#"
host = "test"
[github]
owner = "legacy-owner"
repos = ["alpha"]
branch_prefix = ""
wrapper = "w"
"#,
        )
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(
            cfg.github.clone_url_for("alpha"),
            "https://github.com/legacy-owner/alpha.git"
        );
        assert_eq!(
            cfg.resolve_forge_repo("alpha").unwrap().clone_url,
            "https://github.com/legacy-owner/alpha.git"
        );

        let cfg: Config = toml::from_str("host = \"test\"\n").unwrap();
        cfg.validate().unwrap();
        let resolved = cfg.resolve_forge_repo("hgl-compiler").unwrap();
        assert_eq!(resolved.owner, crate::default_legacy_owner());
        assert_eq!(
            resolved.clone_url,
            "https://github.com/hhenson/hgl-compiler.git"
        );
    }

    #[test]
    fn save_preserves_legacy_defaults_and_omits_unselected_legacy_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let legacy: Config = toml::from_str(
            r#"
host = "test"
[github]
owner = "legacy-owner"
repos = ["alpha"]
branch_prefix = ""
wrapper = "w"
"#,
        )
        .unwrap();
        legacy.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("clone_url = \"https://github.com/{owner}/{repo}.git\""));
        Config::load(&path).unwrap();

        let named: Config = toml::from_str(MIXED).unwrap();
        named.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("owner = \"hhenson\""));
        assert!(!text.contains("clone_url = \"https://github.com/{owner}/{repo}.git\""));
        let loaded = Config::load(&path).unwrap();
        assert_eq!(
            loaded.resolve_forge_repo("alpha").unwrap().owner,
            "fork-owner"
        );
    }

    #[test]
    fn omitted_legacy_values_are_upgraded_from_the_deployment_example() {
        let cfg: Config = toml::from_str(&format!(
            "host = \"test\"\n{}",
            include_str!("../../../examples/hgl-github.toml")
        ))
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.github.owner, crate::default_legacy_owner());
        assert_eq!(cfg.github.clone_url, crate::default_clone_url());
        let resolved = cfg.resolve_forge_repo("hgl-compiler").unwrap();
        assert_eq!(resolved.owner, "hhenson");
        assert_eq!(
            resolved.clone_url,
            "https://github.com/hhenson/hgl-compiler.git"
        );
        assert_eq!(resolved.api_base, "https://api.github.com");
        assert!(!resolved.legacy_github);
    }

    #[test]
    fn profile_tokens_name_known_profiles_and_never_give_forgejo_the_github_token() {
        let mut cfg: Config = toml::from_str(&format!(
            "{LOOPBACK}\n[github]\nrepos = [\"demo\"]\nbranch_prefix = \"codex/\"\n\
             wrapper = \"demo\"\ntoken_file = \"/private/github.token\"\n\
             [github.profile_tokens]\nlocal = \"/private/local.token\"\n"
        ))
        .unwrap();
        cfg.validate().unwrap();
        let demo = cfg.resolve_forge_repo("demo").unwrap();
        assert_eq!(cfg.profile_token_file(&demo), Some("/private/local.token"));
        // The credential stays out of `[forge]` when saved.
        let saved = cfg.to_toml().unwrap();
        let reloaded: Config = toml::from_str(&saved).unwrap();
        assert_eq!(reloaded.github.profile_tokens, cfg.github.profile_tokens);
        assert!(!toml::to_string(&cfg.forge).unwrap().contains("local.token"));

        cfg.github.profile_tokens.clear();
        cfg.validate().unwrap();
        assert_eq!(
            cfg.profile_token_file(&demo),
            None,
            "never the GitHub token"
        );
        let mut github = demo.clone();
        github.provider = ForgeProvider::Github;
        assert_eq!(
            cfg.profile_token_file(&github),
            Some("/private/github.token")
        );

        cfg.github
            .profile_tokens
            .insert("missing".into(), "/private/x.token".into());
        let error = cfg.validate().unwrap_err().to_string();
        assert!(error.contains("github.profile_tokens.missing"), "{error}");
        cfg.github.profile_tokens = [("local".to_owned(), " ".to_owned())].into();
        let error = cfg.validate().unwrap_err().to_string();
        assert!(error.contains("github.profile_tokens.local"), "{error}");
        cfg.forge = None;
        cfg.github.profile_tokens = [("local".to_owned(), "/x".to_owned())].into();
        assert!(cfg.validate().is_err(), "a profile token needs [forge]");
    }

    #[test]
    fn omitted_legacy_table_uses_the_named_profile() {
        let cfg: Config = toml::from_str(
            r#"
host = "test"
[forge]
default_profile = "main"
[forge.profiles.main]
provider = "forgejo"
owner = "acme"
web_base = "https://forge.example.test/root"
api_base = "https://forge.example.test/root/api/v1"
clone_url = "https://forge.example.test/root/{owner}/{repo}.git"
"#,
        )
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.github.owner, crate::default_legacy_owner());
        assert_eq!(cfg.github.clone_url, crate::default_clone_url());
        assert_eq!(
            cfg.resolve_forge_repo("hgl-compiler").unwrap().owner,
            "acme"
        );
    }

    #[test]
    fn equal_mixed_settings_agree() {
        let cfg: Config = toml::from_str(
            r#"
host = "test"
[github]
owner = "acme"
repos = ["alpha"]
branch_prefix = ""
wrapper = "w"
clone_url = "https://forge.example.test/{owner}/{repo}.git"
web_url = "https://forge.example.test/"
[forge]
default_profile = "main"
[forge.profiles.main]
provider = "forgejo"
owner = "acme"
web_base = "https://forge.example.test"
api_base = "https://forge.example.test/api/v1"
clone_url = "https://forge.example.test/{owner}/{repo}.git"
"#,
        )
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.resolve_forge_repo("alpha").unwrap().owner, "acme");
    }

    #[test]
    fn contradictory_settings_identify_each_conflicting_key() {
        for (legacy, legacy_key, new_key) in [
            ("owner = \"hhenson\"", "owner", "owner"),
            (
                "clone_url = \"https://old.example.test/{owner}/{repo}.git\"",
                "clone_url",
                "clone_url",
            ),
            (
                "web_url = \"https://old.example.test/root\"",
                "web_url",
                "web_base",
            ),
        ] {
            let cfg: Config = toml::from_str(&format!(
                r#"
host = "test"
[github]
repos = ["alpha"]
branch_prefix = ""
wrapper = "w"
{legacy}
[forge]
default_profile = "main"
[forge.profiles.main]
provider = "forgejo"
owner = "new-owner"
web_base = "https://new.example.test/root"
api_base = "https://new.example.test/root/api/v1"
clone_url = "https://new.example.test/root/{{owner}}/{{repo}}.git"
"#
            ))
            .unwrap();
            let error = cfg.validate().unwrap_err().to_string();
            assert!(error.contains(&format!("github.{legacy_key}")), "{error}");
            assert!(
                error.contains(&format!("forge.profiles.main.{new_key}")),
                "{error}"
            );
        }
    }

    #[test]
    fn conflicts_are_checked_without_a_default_profile() {
        for (legacy, legacy_key, new_key) in [
            ("owner = \"hhenson\"", "owner", "owner"),
            (
                "clone_url = \"https://old.example.test/{owner}/{repo}.git\"",
                "clone_url",
                "clone_url",
            ),
            (
                "web_url = \"https://old.example.test/root\"",
                "web_url",
                "web_base",
            ),
        ] {
            let cfg: Config = toml::from_str(&format!(
                r#"
host = "test"
[github]
repos = ["alpha"]
branch_prefix = ""
wrapper = "w"
{legacy}
[forge.profiles.main]
provider = "forgejo"
owner = "new-owner"
web_base = "https://new.example.test/root"
api_base = "https://new.example.test/root/api/v1"
clone_url = "https://new.example.test/root/{{owner}}/{{repo}}.git"
[forge.repos.alpha]
profile = "main"
"#
            ))
            .unwrap();
            let error = cfg.validate().unwrap_err().to_string();
            assert!(error.contains(&format!("github.{legacy_key}")), "{error}");
            assert!(
                error.contains(&format!("forge.profiles.main.{new_key}")),
                "{error}"
            );
        }
    }

    #[test]
    fn default_profile_conflicts_are_checked_with_an_empty_inventory() {
        for (legacy, legacy_key, new_key) in [
            ("owner = \"old-owner\"", "owner", "owner"),
            (
                "clone_url = \"https://old.example.test/{owner}/{repo}.git\"",
                "clone_url",
                "clone_url",
            ),
            (
                "web_url = \"https://old.example.test/root\"",
                "web_url",
                "web_base",
            ),
        ] {
            let cfg: Config = toml::from_str(&format!(
                r#"
host = "test"
[github]
repos = []
branch_prefix = ""
wrapper = "w"
{legacy}
[forge]
default_profile = "main"
[forge.profiles.main]
provider = "forgejo"
owner = "new-owner"
web_base = "https://new.example.test/root"
api_base = "https://new.example.test/root/api/v1"
clone_url = "https://new.example.test/root/{{owner}}/{{repo}}.git"
"#
            ))
            .unwrap();
            for error in [
                cfg.validate().unwrap_err().to_string(),
                cfg.resolve_forge_profile("main").unwrap_err().to_string(),
            ] {
                assert!(error.contains(&format!("github.{legacy_key}")), "{error}");
                assert!(
                    error.contains(&format!("forge.profiles.main.{new_key}")),
                    "{error}"
                );
            }
        }
    }

    #[test]
    fn single_user_bot_differs_from_every_resolved_owner() {
        let mut cfg = Config::new("test");
        cfg.github.repos = vec!["alpha".into(), "beta".into()];
        cfg.forge = Some(Forge {
            default_profile: Some("main".into()),
            profiles: BTreeMap::from([(
                "main".into(),
                ForgeProfile {
                    provider: ForgeProvider::Forgejo,
                    owner: "acme".into(),
                    web_base: "https://forge.example.test/root".into(),
                    api_base: "https://forge.example.test/root/api/v1".into(),
                    clone_url: "https://forge.example.test/root/{owner}/{repo}.git".into(),
                },
            )]),
            repos: BTreeMap::from([(
                "beta".into(),
                ForgeRepoOverride {
                    profile: None,
                    owner: Some("beta-owner".into()),
                },
            )]),
            ..Default::default()
        });
        for bot in ["acme", "beta-owner"] {
            cfg.github.note_authors = vec![bot.into()];
            cfg.single_user = Some(crate::SingleUser {
                fleet_bot: bot.into(),
                ..Default::default()
            });
            let error = cfg.validate().unwrap_err().to_string();
            assert!(error.contains("separate fleet bot"), "{error}");
        }
        cfg.github.note_authors = vec!["separate-bot".into()];
        cfg.single_user = Some(crate::SingleUser {
            fleet_bot: "separate-bot".into(),
            ..Default::default()
        });
        cfg.validate().unwrap();

        let compiled_owner = crate::default_legacy_owner();
        cfg.github.note_authors = vec![compiled_owner.clone()];
        cfg.single_user = Some(crate::SingleUser {
            fleet_bot: compiled_owner,
            ..Default::default()
        });
        cfg.validate().unwrap();
    }

    #[test]
    fn public_profiles_reject_credentials_and_unknown_repo_overrides() {
        assert!(
            toml::from_str::<Config>(
                r#"
host = "test"
[forge.profiles.main]
provider = "forgejo"
owner = "acme"
web_base = "https://forge.example.test"
api_base = "https://forge.example.test/api/v1"
clone_url = "https://forge.example.test/{owner}/{repo}.git"
token_file = "secret"
"#
            )
            .is_err()
        );
        let mut cfg: Config = toml::from_str(MIXED).unwrap();
        cfg.forge
            .as_mut()
            .unwrap()
            .repos
            .insert("unknown".into(), ForgeRepoOverride::default());
        assert!(cfg.validate().unwrap_err().to_string().contains("unknown"));
    }

    #[test]
    fn profile_and_override_validation_rejects_unsafe_owners_and_urls() {
        let profile = ForgeProfile {
            provider: ForgeProvider::Forgejo,
            owner: "acme".into(),
            web_base: "https://forge.example.test/root".into(),
            api_base: "https://forge.example.test/root/api/v1".into(),
            clone_url: "https://forge.example.test/root/{owner}/{repo}.git".into(),
        };
        for owner in ["", ".", "..", "../evil", "a/b", " acme", "acme ", "{repo}"] {
            let mut bad = profile.clone();
            bad.owner = owner.into();
            assert!(bad.validate("forge.profiles.main").is_err(), "{owner}");
        }
        for api_base in [
            "///",
            "ftp://forge.example.test/api",
            "https://user:secret@forge.example.test/api",
            "https://forge.example.test/api?token=secret",
            "https://forge.example.test/api#fragment",
            "https://forge.example.test/api\r\nX-Hdr:1",
            "https://forge.example.test/api\nv1",
            "https://forge.example.test/api\tv1",
            "https://forge.example.test/api\x1b[31m",
            "https://forge.example.test/api v1",
        ] {
            let mut bad = profile.clone();
            bad.api_base = api_base.into();
            assert!(bad.validate("forge.profiles.main").is_err(), "{api_base}");
        }
        for (field, value) in [
            ("web_base", "https://user:secret@forge.example.test/root"),
            ("web_base", "https://forge.example.test/root\0x"),
            ("web_base", "https://forge.example.test/root x"),
            (
                "clone_url",
                "https://user:secret@forge.example.test/{owner}/{repo}.git",
            ),
            (
                "clone_url",
                "ssh://git:secret@forge.example.test/{owner}/{repo}.git",
            ),
            (
                "clone_url",
                "https://forge.example.test/{owner}/{repo}.git?token=secret",
            ),
            (
                "clone_url",
                "https://forge.example.test/{owner}/{repo}.git#fragment",
            ),
        ] {
            let mut bad = profile.clone();
            match field {
                "web_base" => bad.web_base = value.into(),
                _ => bad.clone_url = value.into(),
            }
            assert!(bad.validate("forge.profiles.main").is_err(), "{value}");
        }
        let mut ssh = profile.clone();
        ssh.clone_url = "ssh://git@forge.example.test/{owner}/{repo}.git".into();
        ssh.validate("forge.profiles.main").unwrap();

        let mut cfg: Config = toml::from_str(MIXED).unwrap();
        cfg.forge
            .as_mut()
            .unwrap()
            .repos
            .get_mut("beta")
            .unwrap()
            .owner = Some("../evil".into());
        assert!(cfg.validate().is_err());
    }
}
