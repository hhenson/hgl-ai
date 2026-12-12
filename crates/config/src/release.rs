//! Release-back settings under `[release]` (hgl-ai#835, #839).
//!
//! Owned by the release-back slices (`#835`–`#837`). Resolves the public release
//! destination independently via `release.profile` against `#847`'s named forge profiles,
//! keeps commit identity, pin overrides and candidate checks here, and isolates private
//! credential file references outside public profile projections.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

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

/// A required hosted workflow check on a release candidate (FORGE-9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseCheck {
    pub workflow: String,
    pub job: String,
}

/// Per-repository release-back settings: `[release.repos.<repo>]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReleaseRepoConfig {
    /// Private, repository-scoped fleet App grant for owner-invoked publication.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub publication_token_file: Option<String>,
    /// Override clone URL for this repository's working fork (for example local bare paths).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fork_url: Option<String>,
    /// Override clone URL for this repository's public destination.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_url: Option<String>,
    /// Legacy slice 0 (#824) archive mirror path/URL for repositories imported ahead of
    /// cut-over step 3 (§12.8). Configured per repository only; never read once confirmed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub legacy_archive: Option<String>,
    /// Explicit mapping from submodule path in this repository to pinned fleet repository name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub pins: BTreeMap<String, String>,
    /// Required hosted checks for release candidates (FORGE-9, used by slice 4b).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<ReleaseCheck>,
}

fn reject_credential_or_query_url(field: &str, name: &str, value: &str) -> Result<(), String> {
    let trimmed = value.trim();
    if let Some(after_scheme) = trimmed.find("://").map(|i| &trimmed[i + 3..]) {
        let authority_end = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        if after_scheme[..authority_end].contains('@') {
            return Err(format!(
                "{field}.{name} must not embed credentials or userinfo in the URL"
            ));
        }
        if after_scheme.contains('?') || after_scheme.contains('#') {
            return Err(format!(
                "{field}.{name} must not contain a URL query or fragment"
            ));
        }
    } else if !trimmed.starts_with('/')
        && !trimmed.starts_with('.')
        && let Some((authority, path)) = trimmed.split_once(':')
    {
        if authority.contains('@') {
            return Err(format!(
                "{field}.{name} must not embed credentials or userinfo in the remote address"
            ));
        }
        if path.contains('?') || path.contains('#') {
            return Err(format!(
                "{field}.{name} must not contain a URL query or fragment"
            ));
        }
    }
    Ok(())
}

impl ReleaseRepoConfig {
    pub fn validate(&self, field: &str) -> Result<(), String> {
        for (name, value) in [
            ("fork_url", &self.fork_url),
            ("public_url", &self.public_url),
            ("legacy_archive", &self.legacy_archive),
        ] {
            if let Some(v) = value {
                if v.trim().is_empty() || v.chars().any(char::is_control) {
                    return Err(format!(
                        "{field}.{name} must be non-empty without control characters"
                    ));
                }
                reject_credential_or_query_url(field, name, v)?;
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

/// Release-back configuration under `[release]` (hgl-ai#835, #839).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReleaseConfig {
    /// Named forge profile in `[forge.profiles.<id>]` used as the public release destination.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Commit author/committer identity for release commits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identity: Option<CommitIdentity>,
    /// Private credential file paths keyed by forge profile id (`[release.credentials]`).
    /// Never stored inside public `[forge.profiles.<id>]` projections.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub credentials: BTreeMap<String, String>,
    /// Login of the identity whose comments carry release replies (FORGE-11). Only its
    /// comments are read for a reply marker, so outside text cannot stand in for a reply.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_author: Option<String>,
    /// Token file of the fleet App for the public API: check runs and replies (FORGE-10).
    /// Kept apart from `credentials`, whose release identity only pushes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_token_file: Option<String>,
    /// Per-repository release-back overrides (`[release.repos.<repo>]`).
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub repos: BTreeMap<String, ReleaseRepoConfig>,
}

impl ReleaseConfig {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(profile) = &self.profile
            && (profile.trim().is_empty() || profile.chars().any(char::is_control))
        {
            return Err("release.profile must be non-empty without control characters".into());
        }
        if let Some(identity) = &self.identity {
            identity.validate("release.identity")?;
        }
        if let Some(login) = &self.reply_author
            && (login.trim().is_empty()
                || login.chars().any(|c| c.is_control() || c.is_whitespace()))
        {
            return Err("release.reply_author must be a login without whitespace".into());
        }
        if let Some(file) = &self.api_token_file
            && (file.trim().is_empty() || file.chars().any(char::is_control))
        {
            return Err(
                "release.api_token_file must be non-empty without control characters".into(),
            );
        }
        for (profile, file) in &self.credentials {
            if profile.trim().is_empty() || profile.chars().any(char::is_control) {
                return Err("release.credentials: invalid profile id".into());
            }
            if file.trim().is_empty() || file.chars().any(char::is_control) {
                return Err(format!(
                    "release.credentials.{profile}: token file path must be non-empty without control characters"
                ));
            }
        }
        let mut publications = std::collections::BTreeSet::new();
        for (repo, cfg) in &self.repos {
            if repo.chars().any(char::is_uppercase) {
                return Err("release.repos: repository names must be lower case".into());
            }
            if let Some(path) = &cfg.publication_token_file
                && (path.trim().is_empty()
                    || path.chars().any(char::is_control)
                    || !publications.insert(std::path::Path::new(path))
                    || Some(path) == self.api_token_file.as_ref()
                    || self.credentials.values().any(|p| p == path))
            {
                return Err(format!(
                    "release.repos.{repo} needs a separate publication_token_file"
                ));
            }
            cfg.validate(&format!("release.repos.{repo}"))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_config_round_trips_independently_of_forge_profiles() {
        let raw = r#"
profile = "public-gh"

[identity]
name = "Fleet Release"
email = "release@example.test"

[credentials]
internal = "/var/lib/fleet/forgejo.token"
public-gh = "/var/lib/fleet/github.token"

[repos.app]
legacy_archive = "/var/lib/fleet/archive/app.git"
pins = { "deps/lib" = "lib" }
"#;
        let parsed: ReleaseConfig = toml::from_str(raw).unwrap();
        parsed.validate().unwrap();
        assert_eq!(parsed.profile.as_deref(), Some("public-gh"));
        assert_eq!(
            parsed
                .repos
                .get("app")
                .and_then(|r| r.legacy_archive.as_deref()),
            Some("/var/lib/fleet/archive/app.git")
        );

        // Reject embedded credentials, queries, and fragments on repository URL overrides.
        for bad in [
            "https://user:supersecret@forge.example.invalid/org/app.git",
            "https://forge.example.invalid/org/app.git?token=topsecret",
            "https://forge.example.invalid/org/app.git#frag",
            "git@forge.example.invalid:org/app.git",
        ] {
            let repo_cfg = ReleaseRepoConfig {
                fork_url: Some(bad.into()),
                ..Default::default()
            };
            let err = repo_cfg.validate("release.repos.app").unwrap_err();
            assert!(
                !err.contains("supersecret") && !err.contains("topsecret"),
                "{err}"
            );
        }
        assert_eq!(
            parsed.credentials.get("internal").map(String::as_str),
            Some("/var/lib/fleet/forgejo.token")
        );
        let serialized = toml::to_string(&parsed).unwrap();
        let reparsed: ReleaseConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(parsed, reparsed);
    }

    #[test]
    fn commit_identity_rejects_unsafe_characters() {
        let ok = CommitIdentity {
            name: "Fleet Bot".into(),
            email: "bot@example.test".into(),
        };
        assert!(ok.validate("release.identity").is_ok());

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
            assert!(bad.validate("release.identity").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn uppercase_repo_keys_are_rejected() {
        let raw = r#"
[repos.BadName]
fork_url = "file:///srv/fork.git"
"#;
        let parsed: ReleaseConfig = toml::from_str(raw).unwrap();
        assert!(parsed.validate().is_err());
    }
}
