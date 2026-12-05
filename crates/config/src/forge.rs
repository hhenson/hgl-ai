//! Named forge profiles and per-repository resolution under `[forge]`.

use std::collections::BTreeMap;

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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Forge {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub profiles: BTreeMap<String, ForgeProfile>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub repos: BTreeMap<String, ForgeRepoOverride>,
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

impl Forge {
    pub fn validate(&self) -> std::result::Result<(), String> {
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
        let Some(forge) = &self.forge else {
            legacy_profile(&self.github).map_err(ConfigError::Invalid)?;
            return Ok(());
        };
        forge.validate().map_err(ConfigError::Invalid)?;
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
