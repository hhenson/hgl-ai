//! Shared named-profile forge configuration under `[forge]` (hgl-ai#820, #839, #847).
//!
//! Matches the `#839` / `#847` shared configuration contract:
//! - `forge.default_profile`: default profile id for fleet repositories.
//! - `forge.profiles.<id>`: `{ provider, web_base, api_base, clone_url, owner }`
//!   (public projection only; private credential references live with each consumer).
//! - `forge.repos.<repo>`: `{ profile, owner }` optional per-repository override.
//!
//! No external host, owner, service address, or credential is hard-coded here.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Supported forge provider implementations (FORGE-2, #820).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForgeProvider {
    /// Internal Forgejo instance (primary working forge).
    Forgejo,
    /// GitHub provider (preserved alongside Forgejo).
    Github,
}

impl ForgeProvider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Forgejo => "forgejo",
            Self::Github => "github",
        }
    }
}

/// One named forge profile under `[forge.profiles.<id>]`.
///
/// Intentionally contains no credential or token-file path so profiles are safe for
/// public projections such as console link metadata (#839/#847).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgeProfile {
    pub provider: ForgeProvider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub web_base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_base: Option<String>,
    /// Clone URL template (`{owner}` and `{repo}` are replaced).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clone_url: Option<String>,
}

impl ForgeProfile {
    pub fn validate(&self, field: &str) -> Result<(), String> {
        for (name, value) in [
            ("owner", &self.owner),
            ("web_base", &self.web_base),
            ("api_base", &self.api_base),
            ("clone_url", &self.clone_url),
        ] {
            if let Some(v) = value
                && (v.trim().is_empty() || v.chars().any(char::is_control))
            {
                return Err(format!(
                    "{field}.{name} must be non-empty without control characters"
                ));
            }
        }
        Ok(())
    }
}

/// Per-repository override under `[forge.repos.<repo>]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ForgeRepoOverride {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

impl ForgeRepoOverride {
    pub fn validate(&self, field: &str) -> Result<(), String> {
        for (name, value) in [("profile", &self.profile), ("owner", &self.owner)] {
            if let Some(v) = value
                && (v.trim().is_empty() || v.chars().any(char::is_control))
            {
                return Err(format!(
                    "{field}.{name} must be non-empty without control characters"
                ));
            }
        }
        Ok(())
    }
}

/// Shared named-profile forge table under `[forge]` (`Config.forge: Option<Forge>`).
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

/// Resolved, credential-free forge profile for one repository or named target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedForge {
    pub profile_id: String,
    pub provider: ForgeProvider,
    pub owner: String,
    pub web_base: Option<String>,
    pub api_base: Option<String>,
    /// Optional clone URL template (`{owner}` and `{repo}` placeholders).
    /// May be `None` when a consumer supplies a per-repository clone URL override.
    pub clone_url: Option<String>,
    /// True only when synthesized from legacy `[github]` with no `[forge]` profile.
    pub legacy_github: bool,
}

impl ResolvedForge {
    pub fn clone_url_for(&self, repo: &str) -> Option<String> {
        self.clone_url
            .as_deref()
            .map(|template| render_clone_url(template, &self.owner, repo))
    }
}

impl Forge {
    pub fn validate(&self) -> Result<(), String> {
        for (id, profile) in &self.profiles {
            if id.trim().is_empty() || id.chars().any(char::is_control) {
                return Err(
                    "forge.profiles: profile id must be non-empty without control characters"
                        .into(),
                );
            }
            profile.validate(&format!("forge.profiles.{id}"))?;
        }
        if let Some(default_id) = &self.default_profile
            && !self.profiles.contains_key(default_id)
        {
            return Err(format!(
                "forge.default_profile references unknown profile {default_id:?}"
            ));
        }
        for (repo, ov) in &self.repos {
            if repo.chars().any(char::is_uppercase) {
                return Err("forge.repos: repository names must be lower case".into());
            }
            ov.validate(&format!("forge.repos.{repo}"))?;
            if let Some(profile_id) = &ov.profile
                && !self.profiles.contains_key(profile_id)
            {
                return Err(format!(
                    "forge.repos.{repo}.profile references unknown profile {profile_id:?}"
                ));
            }
        }
        Ok(())
    }

    /// Resolve a specific named profile id from `[forge.profiles.<id>]`.
    pub fn resolve_profile(
        &self,
        profile_id: &str,
        owner_override: Option<&str>,
        legacy_owner: &str,
        legacy_clone_url: &str,
    ) -> Result<ResolvedForge, String> {
        let profile = self
            .profiles
            .get(profile_id)
            .ok_or_else(|| format!("unknown forge profile {profile_id:?}"))?;
        let owner = owner_override
            .or(profile.owner.as_deref())
            .filter(|s| !s.trim().is_empty())
            .or_else(|| (!legacy_owner.trim().is_empty()).then_some(legacy_owner))
            .ok_or_else(|| format!("forge profile {profile_id:?} has no configured owner"))?
            .to_string();
        let clone_url = profile.clone_url.clone().or_else(|| {
            (profile.provider == ForgeProvider::Github && !legacy_clone_url.trim().is_empty())
                .then(|| legacy_clone_url.to_string())
        });
        Ok(ResolvedForge {
            profile_id: profile_id.to_string(),
            provider: profile.provider,
            owner,
            web_base: profile.web_base.clone(),
            api_base: profile.api_base.clone(),
            clone_url,
            legacy_github: false,
        })
    }

    /// Resolve the working forge profile for `repo` (per-repo override over `default_profile`).
    pub fn resolve_repo(
        &self,
        repo: &str,
        legacy_owner: &str,
        legacy_clone_url: &str,
    ) -> Result<ResolvedForge, String> {
        let key = hgl_ai_proto::repo_key(repo);
        let ov = self.repos.get(&key);
        let profile_id = ov
            .and_then(|o| o.profile.as_deref())
            .or(self.default_profile.as_deref())
            .ok_or_else(|| {
                format!("no forge profile configured for repository {key:?} (set forge.default_profile or forge.repos.{key}.profile)")
            })?;
        self.resolve_profile(
            profile_id,
            ov.and_then(|o| o.owner.as_deref()),
            legacy_owner,
            legacy_clone_url,
        )
    }
}

/// Expand `{owner}` and `{repo}` placeholders in a configured clone URL template.
pub fn render_clone_url(template: &str, owner: &str, repo: &str) -> String {
    template.replace("{owner}", owner).replace("{repo}", repo)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_profiles_resolve_independently_per_repo_and_for_release_target() {
        let raw = r#"
default_profile = "internal"

[profiles.internal]
provider = "forgejo"
owner = "acme-fork"
web_base = "https://forge.example.test/forge"
api_base = "https://forge.example.test/forge/api/v1"
clone_url = "https://forge.example.test/forge/{owner}/{repo}.git"

[profiles.partner]
provider = "github"
owner = "partner-org"
web_base = "https://ghe.example.test"
api_base = "https://ghe.example.test/api/v3"
clone_url = "https://ghe.example.test/{owner}/{repo}.git"

[profiles.public]
provider = "github"
owner = "acme-public"
web_base = "https://public.example.test"
api_base = "https://api.public.example.test"
clone_url = "https://public.example.test/{owner}/{repo}.git"

[repos.beta]
profile = "partner"
owner = "beta-team"
"#;
        let parsed: Forge = toml::from_str(raw).unwrap();
        parsed.validate().unwrap();

        let alpha = parsed.resolve_repo("alpha", "legacy", "").unwrap();
        assert_eq!(alpha.profile_id, "internal");
        assert_eq!(alpha.provider, ForgeProvider::Forgejo);
        assert_eq!(alpha.owner, "acme-fork");
        assert_eq!(
            alpha.clone_url_for("alpha").as_deref(),
            Some("https://forge.example.test/forge/acme-fork/alpha.git")
        );

        let beta = parsed.resolve_repo("beta", "legacy", "").unwrap();
        assert_eq!(beta.profile_id, "partner");
        assert_eq!(beta.provider, ForgeProvider::Github);
        assert_eq!(beta.owner, "beta-team");
        assert_eq!(
            beta.api_base.as_deref(),
            Some("https://ghe.example.test/api/v3")
        );
        assert_eq!(
            beta.clone_url_for("beta").as_deref(),
            Some("https://ghe.example.test/beta-team/beta.git")
        );

        let pub_target = parsed
            .resolve_profile("public", None, "legacy", "")
            .unwrap();
        assert_eq!(pub_target.profile_id, "public");
        assert_eq!(pub_target.owner, "acme-public");

        let serialized = toml::to_string(&parsed).unwrap();
        assert!(!serialized.contains("token_file"));
        let reparsed: Forge = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed, reparsed);
    }

    #[test]
    fn unknown_profile_references_and_token_fields_in_profiles_are_rejected() {
        let bad_default: Forge = toml::from_str(r#"default_profile = "missing""#).unwrap();
        assert!(bad_default.validate().is_err());

        let with_token = r#"
[profiles.internal]
provider = "forgejo"
token_file = "/secret/token"
"#;
        assert!(
            toml::from_str::<Forge>(with_token).is_err(),
            "public ForgeProfile must reject private token_file fields"
        );

        let api_only = r#"
default_profile = "internal"
[profiles.internal]
provider = "forgejo"
owner = "acme"
api_base = "https://forge.example.test/forge/api/v1"
"#;
        let parsed: Forge = toml::from_str(api_only).unwrap();
        parsed.validate().unwrap();
        let resolved = parsed.resolve_repo("alpha", "", "").unwrap();
        assert_eq!(resolved.owner, "acme");
        assert_eq!(
            resolved.api_base.as_deref(),
            Some("https://forge.example.test/forge/api/v1")
        );
        assert_eq!(resolved.clone_url, None);
        assert_eq!(resolved.clone_url_for("alpha"), None);
    }
}
