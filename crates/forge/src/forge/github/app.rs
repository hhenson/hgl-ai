//! Installation tokens for the two identities used on a scheduled release-back tick.

mod service;
pub use service::ReleaseCredentials;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use chrono::{DateTime, Utc};
use rustls::SignatureScheme;
use rustls::pki_types::{PrivateKeyDer, pem::PemObject};
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::http::{Method, Request, Transport};
use crate::{Result, invalid};

/// FORGE-12. Never fall back to the source repository's runner credential.
pub struct TapAccess {
    api: String,
    push: Option<String>,
    url: String,
}

impl TapAccess {
    pub fn load(
        settings: &crate::Settings,
        target: &super::ResolvedRepo,
        land: bool,
    ) -> Result<Self> {
        let tap = &settings.tap;
        if !target.repo.eq_ignore_ascii_case(&tap.repo)
            || settings.release_profile.as_ref().is_some_and(|profile| {
                !target.owner.eq_ignore_ascii_case(&profile.owner)
                    || target.api_base.trim_end_matches('/')
                        != profile.api_base.trim_end_matches('/')
            })
        {
            return Err(invalid(
                "tap target differs from the configured tap or release profile",
            ));
        }
        if land
            && !tap
                .pr_author
                .as_deref()
                .is_some_and(|name| name.ends_with("[bot]"))
        {
            return Err(invalid(
                "configure github.tap.pr_author with the tap App's bot login before landing",
            ));
        }
        let url = super::git::resolved_git_url(target)?;
        let api = super::read_role_token(
            tap.api_token_file
                .as_deref()
                .ok_or_else(|| invalid("configure github.tap.api_token_file for the fleet App"))?
                .as_ref(),
        )?;
        let push = if land {
            let token = super::read_role_token(
                tap.push_token_file
                    .as_deref()
                    .ok_or_else(|| {
                        invalid("configure github.tap.push_token_file for the release App")
                    })?
                    .as_ref(),
            )?;
            if token == api {
                return Err(invalid("tap API and push credentials must differ"));
            }
            Some(token)
        } else {
            None
        };
        Ok(Self { api, push, url })
    }

    /// Ask each installation which repositories its grant can access. This
    /// authenticated endpoint cannot silently fall back to a public tap read.
    pub async fn preflight<G: crate::exec::Gh>(
        gh: &G,
        settings: &crate::Settings,
        target: &super::ResolvedRepo,
        land: bool,
    ) -> Result<()> {
        let access = Self::load(settings, target, land)?;
        let route = "installation/repositories?per_page=2";
        let path = if target.is_default_github_api() {
            route.to_owned()
        } else {
            format!("{}/{route}", target.api_base.trim_end_matches('/'))
        };
        let expected = target.full_name();
        for token in std::iter::once(&access.api).chain(access.push.as_ref()) {
            let body = gh
                .read_bounded_page_with_token(&path, false, 256 << 10, Some(token))
                .await
                .map_err(crate::redacted_gh_error(
                    "cannot verify tap installation grant. Refresh the grants and retry",
                ))?;
            let grant: Value = serde_json::from_str(&body)
                .map_err(|_| invalid("invalid tap installation response"))?;
            let repo = match grant["repositories"].as_array().map(Vec::as_slice) {
                Some([repo]) => repo["full_name"].as_str(),
                _ => None,
            };
            if grant["total_count"] != 1
                || !repo.is_some_and(|name| name.eq_ignore_ascii_case(&expected))
            {
                return Err(invalid(
                    "installation grant must select only the configured tap",
                ));
            }
        }
        Ok(())
    }

    pub fn api<'a, G: crate::exec::Gh>(&'a self, gh: &'a G) -> impl crate::exec::Gh + 'a {
        super::ScopedGh {
            gh,
            token: Some(&self.api),
        }
    }

    pub async fn advance<G: crate::exec::Gh>(
        &self,
        gh: &G,
        base: &str,
        head: &str,
        guard: crate::guard::Guard<'_>,
    ) -> Result<crate::exec::BranchUpdated> {
        let token = self
            .push
            .as_deref()
            .ok_or_else(|| invalid("tap update not authorised"))?;
        gh.update_branch_if(
            &crate::exec::BranchUpdate {
                url: &self.url,
                branch: "main",
                expected: base,
                commit: Some(head),
                token: Some(token),
            },
            &[guard],
        )
        .await
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct App {
    pub app_id: u64,
    pub installation_id: u64,
    pub private_key: PathBuf,
}

#[derive(Clone, Copy)]
enum Scope {
    ReleasePush,
    FleetReplies,
    Publication,
    FleetTap,
}

impl Scope {
    fn permissions(self) -> Value {
        match self {
            Self::ReleasePush => json!({"contents": "write"}),
            Self::Publication => publication_permissions(),
            // runs_at reads Actions runs/jobs; item_state and replies use issue endpoints.
            Self::FleetReplies => json!({"actions": "read", "issues": "write"}),
            // Updating a PR also needs contents write on its head repository.
            Self::FleetTap => {
                json!({"contents":"write","pull_requests":"write","checks":"read","statuses":"read"})
            }
        }
    }
}

/// Owner-invoked release on one public repository. The scheduled watcher never
/// receives this grant. The App can dispatch workflows but cannot push refs.
pub fn publication_permissions() -> Value {
    json!({"actions":"write", "contents":"read", "issues":"read",
           "variables":"read", "secrets":"read"})
}

impl App {
    fn jwt(&self, now: DateTime<Utc>) -> Result<String> {
        let key = PrivateKeyDer::from_pem_file(&self.private_key)
            .map_err(|_| invalid("cannot read App PEM key"))?;
        let key = rustls::crypto::ring::sign::any_supported_type(&key)
            .map_err(|_| invalid("invalid App signing key"))?;
        let signer = key
            .choose_scheme(&[SignatureScheme::RSA_PKCS1_SHA256])
            .ok_or_else(|| invalid("App signing key must support RS256"))?;
        let header = B64.encode(br#"{"alg":"RS256","typ":"JWT"}"#);
        let claims = json!({"iss": self.app_id.to_string(), "iat": now.timestamp() - 60, "exp": now.timestamp() + 540});
        let message = format!("{header}.{}", B64.encode(claims.to_string()));
        let sig = signer
            .sign(message.as_bytes())
            .map_err(|_| invalid("App signing failed"))?;
        Ok(format!("{message}.{}", B64.encode(sig)))
    }

    async fn mint(
        &self,
        http: &dyn Transport,
        scope: Scope,
        profile: &hgl_ai_config::ResolvedProfile,
        repos: &[String],
    ) -> Result<String> {
        let now = Utc::now();
        let jwt = self.jwt(now)?;
        exchange(http, self.installation_id, scope, profile, repos, &jwt, now).await
    }
}

fn valid_token(token: &str) -> bool {
    (20..=4096).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

async fn exchange(
    http: &dyn Transport,
    installation: u64,
    scope: Scope,
    profile: &hgl_ai_config::ResolvedProfile,
    repos: &[String],
    jwt: &str,
    now: DateTime<Utc>,
) -> Result<String> {
    if !profile.api_base.starts_with("https://") || repos.is_empty() || installation == 0 {
        return Err(invalid(
            "App exchange requires HTTPS, an installation ID and selected repositories",
        ));
    }
    let url = format!(
        "{}/app/installations/{installation}/access_tokens",
        profile.api_base.trim_end_matches('/')
    );
    let permissions = scope.permissions();
    let request = json!({"permissions": permissions, "repositories": repos});
    let reply = http
        .send(Request::write(
            Method::Post,
            &url,
            Some(&request),
            Some(&format!("Bearer {jwt}")),
            1024 * 1024,
        ))
        .await?;
    if reply.status != 201 {
        return Err(invalid(format!(
            "App token exchange returned HTTP {}",
            reply.status
        )));
    }
    #[derive(Deserialize)]
    struct Repo {
        full_name: String,
    }
    #[derive(Deserialize)]
    struct Grant {
        token: String,
        expires_at: DateTime<Utc>,
        permissions: BTreeMap<String, String>,
        repositories: Vec<Repo>,
    }
    let mut grant: Grant =
        serde_json::from_str(&reply.body).map_err(|_| invalid("malformed App token grant"))?;
    if grant
        .permissions
        .get("metadata")
        .is_some_and(|v| v == "read")
    {
        grant.permissions.remove("metadata"); // implicit for every installation
    }
    let expected: BTreeSet<_> = repos
        .iter()
        .map(|repo| format!("{}/{repo}", profile.owner).to_ascii_lowercase())
        .collect();
    let actual: BTreeSet<_> = grant
        .repositories
        .into_iter()
        .map(|r| r.full_name.to_ascii_lowercase())
        .collect();
    if actual != expected || json!(grant.permissions) != permissions {
        return Err(invalid("App token grant differs from requested scope"));
    }
    if !(60..=3900).contains(&(grant.expires_at - now).num_seconds()) || !valid_token(&grant.token)
    {
        return Err(invalid("invalid installation token or expiry"));
    }
    Ok(grant.token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::http::{Reply, scripted::Scripted};

    #[tokio::test]
    async fn tap_grants_select_one_repository_and_separate_permissions() {
        let cfg: hgl_ai_config::Config =
            toml::from_str(include_str!("../../../../../examples/release-back.toml")).unwrap();
        let profile = cfg.resolve_forge_profile("github").unwrap();
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        for (scope, permissions) in [
            (Scope::ReleasePush, json!({"contents":"write"})),
            (
                Scope::FleetTap,
                json!({"pull_requests":"write","contents":"write","statuses":"read","checks":"read"}),
            ),
        ] {
            let repo = format!("{}/packages", profile.owner);
            let http =
                Scripted::handler(&profile.api_base, move |request| {
                    assert_eq!(
                        request.body.unwrap(),
                        &json!({"repositories":["packages"],"permissions":permissions})
                    );
                    Ok(Reply::new(201, json!({
                    "token":"fixture-installation-token", "repositories":[{"full_name":repo}],
                    "permissions":permissions,"expires_at":now + chrono::Duration::hours(1),
                }).to_string()))
                });
            exchange(
                &http,
                7,
                scope,
                &profile,
                &["packages".into()],
                "fixture-jwt",
                now,
            )
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn exchange_refuses_wrong_owner_missing_or_extra_repos_stale_and_overbroad_tokens() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let target = hgl_ai_config::ResolvedProfile {
            profile_id: "public".into(),
            provider: hgl_ai_config::ForgeProvider::Github,
            owner: "outside".into(),
            web_base: "https://example.test".into(),
            api_base: "https://api.example.test".into(),
            clone_url: "https://example.test/{owner}/{repo}.git".into(),
            legacy_github: false,
        };
        let secret = "fixture-installation-token";
        let valid = json!({
            "repositories": [{"full_name":"outside/lib"}],
            "permissions": {"contents":"write", "metadata":"read"},
            "expires_at": now + chrono::Duration::hours(1),
            "token": secret
        });
        for (field, value) in [
            ("repositories", json!([])),
            ("repositories", json!([{"full_name":"unrelated/lib"}])),
            (
                "repositories",
                json!([{"full_name":"outside/lib"},{"full_name":"outside/another"}]),
            ),
            ("permissions", json!({"contents":"write","actions":"write"})),
            ("permissions", json!({"issues":"write"})),
            ("expires_at", json!(now)),
            ("expires_at", json!(now + chrono::Duration::days(1))),
            ("token", json!("malformed\ntoken")),
        ] {
            let mut grant = valid.clone();
            grant[field] = value;
            let http = Scripted::handler(&target.api_base, move |_| {
                Ok(Reply::new(201, grant.to_string()))
            });
            let err = exchange(
                &http,
                7,
                Scope::ReleasePush,
                &target,
                &["lib".into()],
                "fixture-jwt",
                now,
            )
            .await
            .unwrap_err();
            assert!(!err.to_string().contains(secret));
        }
    }
}
