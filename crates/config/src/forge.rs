//! Pluggable forge and release-back settings under `[forge]` (hgl-ai#820, #835, #839).
//!
//! No external host, owner, service address, or commit identity is hard-coded here:
//! every value comes from configuration.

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

/// Author and committer identity used when constructing release commits (FORGE-6, #839).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitIdentity {
    pub name: String,
    pub email: String,
}

impl CommitIdentity {
    pub fn validate(&self, field: &str) -> Result<(), String> {
        let bad = |s: &str| {
            s.trim().is_empty()
                || s.chars()
                    .any(|c| c.is_control() || matches!(c, '<' | '>' | '\n' | '\r'))
        };
        if bad(&self.name) {
            return Err(format!(
                "{field}.name must be non-empty without control characters or angle brackets"
            ));
        }
        if bad(&self.email) || self.email.chars().any(char::is_whitespace) {
            return Err(format!(
                "{field}.email must be non-empty without whitespace, control characters or angle brackets"
            ));
        }
        Ok(())
    }
}

/// Configured forge endpoint (fleet-wide, per-repository, or public release destination).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ForgeEndpoint {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<ForgeProvider>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_base: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_base: Option<String>,
    /// Clone URL template (`{owner}` and `{repo}` are replaced).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clone_url: Option<String>,
    /// Credential file for this endpoint (API and Git HTTP authentication).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_file: Option<String>,
}

impl ForgeEndpoint {
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    pub fn validate(&self, field: &str) -> Result<(), String> {
        for (name, value) in [
            ("owner", &self.owner),
            ("api_base", &self.api_base),
            ("web_base", &self.web_base),
            ("clone_url", &self.clone_url),
            ("token_file", &self.token_file),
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

/// A required hosted workflow check on a release candidate (FORGE-9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseCheck {
    pub workflow: String,
    pub job: String,
}

/// Per-repository release-back settings: `[forge.release.repos.<repo>]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReleaseBackRepoConfig {
    /// Override clone URL for this repository's working fork.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fork_url: Option<String>,
    /// Override clone URL for this repository's public destination.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    /// Explicit mapping from submodule path in this repository to pinned fleet repository name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub pins: BTreeMap<String, String>,
    /// Required hosted checks for release candidates (FORGE-9, used by slice 4b).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<ReleaseCheck>,
}

impl ReleaseBackRepoConfig {
    pub fn validate(&self, field: &str) -> Result<(), String> {
        for (name, value) in [
            ("fork_url", &self.fork_url),
            ("public_url", &self.public_url),
        ] {
            if let Some(v) = value
                && (v.trim().is_empty() || v.chars().any(char::is_control))
            {
                return Err(format!(
                    "{field}.{name} must be non-empty without control characters"
                ));
            }
        }
        for (path, target) in &self.pins {
            if path.trim().is_empty() || path.chars().any(char::is_control) {
                return Err(format!("{field}.pins: invalid submodule path"));
            }
            if target.trim().is_empty() || target.chars().any(char::is_uppercase) {
                return Err(format!(
                    "{field}.pins.{path}: target repository name must be non-empty lower case"
                ));
            }
        }
        Ok(())
    }
}

/// Release-back settings under `[forge.release]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReleaseBackConfig {
    /// Commit author/committer identity for release commits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<CommitIdentity>,
    /// Public destination forge endpoint for release-back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public: Option<ForgeEndpoint>,
    /// Per-repository release-back overrides (`[forge.release.repos.<repo>]`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub repos: BTreeMap<String, ReleaseBackRepoConfig>,
}

impl ReleaseBackConfig {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    pub fn validate(&self) -> Result<(), String> {
        if let Some(identity) = &self.identity {
            identity.validate("forge.release.identity")?;
        }
        if let Some(public) = &self.public {
            public.validate("forge.release.public")?;
        }
        for (repo, cfg) in &self.repos {
            if repo.chars().any(char::is_uppercase) {
                return Err("forge.release.repos: repository names must be lower case".into());
            }
            cfg.validate(&format!("forge.release.repos.{repo}"))?;
        }
        Ok(())
    }
}

/// Pluggable forge configuration under `[forge]` (FORGE-2, #820, #839).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Forge {
    /// Default working forge provider (`forgejo` or `github`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<ForgeProvider>,
    /// Repository owner/namespace on the working forge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Base URL for the working forge API (e.g. Forgejo `/api/v1` base).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_base: Option<String>,
    /// Base web URL for the working forge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_base: Option<String>,
    /// Clone URL template (`{owner}` and `{repo}` are replaced).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clone_url: Option<String>,
    /// Credential file for the working forge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_file: Option<String>,
    /// Per-repository working forge overrides (`[forge.repos.<repo>]`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub repos: BTreeMap<String, ForgeEndpoint>,
    /// Release-back configuration (`[forge.release]`).
    #[serde(skip_serializing_if = "ReleaseBackConfig::is_default")]
    pub release: ReleaseBackConfig,
}

impl Forge {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    pub fn validate(&self) -> Result<(), String> {
        let base = ForgeEndpoint {
            provider: self.provider,
            owner: self.owner.clone(),
            api_base: self.api_base.clone(),
            web_base: self.web_base.clone(),
            clone_url: self.clone_url.clone(),
            token_file: self.token_file.clone(),
        };
        base.validate("forge")?;
        for (repo, endpoint) in &self.repos {
            if repo.chars().any(char::is_uppercase) {
                return Err("forge.repos: repository names must be lower case".into());
            }
            endpoint.validate(&format!("forge.repos.{repo}"))?;
        }
        self.release.validate()
    }

    /// Resolve the working forge endpoint for `repo`, merging per-repo overrides over fleet defaults.
    pub fn endpoint_for(&self, repo: &str) -> ForgeEndpoint {
        let per_repo = self.repos.get(repo);
        ForgeEndpoint {
            provider: per_repo.and_then(|r| r.provider).or(self.provider),
            owner: per_repo
                .and_then(|r| r.owner.clone())
                .or_else(|| self.owner.clone()),
            api_base: per_repo
                .and_then(|r| r.api_base.clone())
                .or_else(|| self.api_base.clone()),
            web_base: per_repo
                .and_then(|r| r.web_base.clone())
                .or_else(|| self.web_base.clone()),
            clone_url: per_repo
                .and_then(|r| r.clone_url.clone())
                .or_else(|| self.clone_url.clone()),
            token_file: per_repo
                .and_then(|r| r.token_file.clone())
                .or_else(|| self.token_file.clone()),
        }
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
    fn forge_config_round_trips_for_forgejo_and_github() {
        let raw = r#"
provider = "forgejo"
owner = "acme"
api_base = "https://forge.example.test/api/v1"
web_base = "https://forge.example.test"
clone_url = "https://forge.example.test/{owner}/{repo}.git"
token_file = "/var/lib/fleet/forge.token"

[repos.legacy]
provider = "github"
owner = "acme-public"
clone_url = "https://public.example.test/{owner}/{repo}.git"

[release.identity]
name = "Fleet Release"
email = "release@example.test"

[release.public]
provider = "github"
owner = "acme-public"
clone_url = "https://public.example.test/{owner}/{repo}.git"

[release.repos.app]
pins = { "deps/lib" = "lib" }
"#;
        let parsed: Forge = toml::from_str(raw).unwrap();
        parsed.validate().unwrap();
        assert_eq!(parsed.provider, Some(ForgeProvider::Forgejo));
        let app_ep = parsed.endpoint_for("app");
        assert_eq!(app_ep.provider, Some(ForgeProvider::Forgejo));
        assert_eq!(app_ep.owner.as_deref(), Some("acme"));
        assert_eq!(
            render_clone_url(app_ep.clone_url.as_deref().unwrap(), "acme", "app"),
            "https://forge.example.test/acme/app.git"
        );
        let legacy_ep = parsed.endpoint_for("legacy");
        assert_eq!(legacy_ep.provider, Some(ForgeProvider::Github));
        assert_eq!(legacy_ep.owner.as_deref(), Some("acme-public"));
        let serialized = toml::to_string(&parsed).unwrap();
        let reparsed: Forge = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed, reparsed);
    }

    #[test]
    fn commit_identity_rejects_unsafe_characters() {
        let ok = CommitIdentity {
            name: "Fleet Bot".into(),
            email: "bot@example.test".into(),
        };
        assert!(ok.validate("forge.release.identity").is_ok());

        for bad in [
            CommitIdentity {
                name: "".into(),
                email: "bot@example.test".into(),
            },
            CommitIdentity {
                name: "Bad <name>".into(),
                email: "bot@example.test".into(),
            },
            CommitIdentity {
                name: "Line\nBreak".into(),
                email: "bot@example.test".into(),
            },
            CommitIdentity {
                name: "Fleet".into(),
                email: "has space@example.test".into(),
            },
        ] {
            assert!(bad.validate("forge.release.identity").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn uppercase_repo_keys_are_rejected() {
        let raw = r#"
[release.repos.BadName]
fork_url = "file:///srv/fork.git"
"#;
        let parsed: Forge = toml::from_str(raw).unwrap();
        assert!(parsed.validate().is_err());
    }
}
