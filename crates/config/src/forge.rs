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
        for (name, value, required) in [
            ("owner", &self.owner, true),
            ("web_base", &self.web_base, false),
            ("api_base", &self.api_base, true),
            ("clone_url", &self.clone_url, true),
        ] {
            if (required && value.trim().is_empty()) || value.chars().any(char::is_control) {
                return Err(format!(
                    "{field}.{name} must be {}without control characters",
                    if required { "non-empty and " } else { "" }
                ));
            }
        }
        Ok(())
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
            if id.trim().is_empty() || id.chars().any(char::is_control) {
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
            for (name, value) in [("profile", &override_.profile), ("owner", &override_.owner)] {
                if value
                    .as_ref()
                    .is_some_and(|v| v.trim().is_empty() || v.chars().any(char::is_control))
                {
                    return Err(format!(
                        "{field}.{name} must be non-empty without control characters"
                    ));
                }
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
            None => Ok(legacy_profile(&self.github).for_repo(&key, None)),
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
        let Some(default_id) = &forge.default_profile else {
            return Ok(());
        };
        let profile = forge.profiles.get(default_id).ok_or_else(|| {
            ConfigError::Invalid(format!(
                "forge.default_profile references unknown profile {default_id:?}"
            ))
        })?;
        for (legacy_key, legacy, new_key, new, normalize) in [
            (
                "github.owner",
                self.github.owner.as_str(),
                "owner",
                profile.owner.as_str(),
                false,
            ),
            (
                "github.clone_url",
                self.github.clone_url.as_str(),
                "clone_url",
                profile.clone_url.as_str(),
                false,
            ),
            (
                "github.web_url",
                self.github.web_url.as_str(),
                "web_base",
                profile.web_base.as_str(),
                true,
            ),
        ] {
            let equal = if normalize {
                normalize_base(legacy) == normalize_base(new)
            } else {
                legacy == new
            };
            if !legacy.is_empty() && !equal {
                return Err(ConfigError::Invalid(format!(
                    "conflicting forge settings: {legacy_key} and forge.profiles.{default_id}.{new_key}"
                )));
            }
        }
        Ok(())
    }
}

fn legacy_profile(github: &Github) -> ResolvedProfile {
    ResolvedProfile {
        profile_id: "legacy".into(),
        provider: ForgeProvider::Github,
        owner: github.owner.clone(),
        web_base: normalize_base(&github.web_url),
        api_base: String::new(),
        clone_url: github.clone_url.clone(),
        legacy_github: true,
    }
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
    fn omitted_legacy_values_are_upgraded_from_the_deployment_example() {
        let cfg: Config = toml::from_str(&format!(
            "host = \"test\"\n{}",
            include_str!("../../../examples/hgl-github.toml")
        ))
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.github.owner, "");
        assert_eq!(cfg.github.clone_url, "");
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
        assert_eq!(cfg.github.owner, "");
        assert_eq!(cfg.github.clone_url, "");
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
}
