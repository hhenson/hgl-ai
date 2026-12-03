//! Read the managed OAuth login and the same endpoints as Kimi's `/usage` view.
//!
//! Requests go only to the trusted regional origins named in `[usage.kimi]`
//! (hgl-ai#850). A saved login whose base is not a configured region is not
//! used; a login without a base (or with an unrecognized OAuth host) uses the
//! configured default region.

use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_config::usage::KimiUsage;
use hgl_ai_proto::{Runtime, UsageBucket, UsageRecord, account_fingerprint, utc_stamp};
use serde::Deserialize;
use serde_json::Value;

use crate::{Sources, auth, blocking, parse::Parsed, record};

#[derive(Deserialize)]
struct OAuth {
    storage: String,
    key: String,
    #[serde(alias = "oauthHost")]
    oauth_host: Option<String>,
}

#[derive(Deserialize)]
struct Provider {
    base_url: Option<String>,
    oauth: OAuth,
}

#[derive(Deserialize)]
struct Config {
    providers: std::collections::BTreeMap<String, toml::Value>,
}

#[derive(Deserialize)]
struct Credential {
    #[serde(default)]
    access_token: String,
    #[serde(default)]
    refresh_token: String,
}

fn saved_oauth(home: &Path, managed: &str) -> Option<(Provider, Credential)> {
    let config = auth::read(&home.join("config.toml"))?;
    parse_oauth(
        &config,
        |name| auth::read(&home.join("credentials").join(name)),
        managed,
    )
}

fn parse_oauth(
    config: &[u8],
    read: impl FnOnce(&str) -> Option<Vec<u8>>,
    managed: &str,
) -> Option<(Provider, Credential)> {
    let mut config: Config = toml::from_str(std::str::from_utf8(config).ok()?).ok()?;
    let provider: Provider = config.providers.remove(managed)?.try_into().ok()?;
    let key = provider
        .oauth
        .key
        .strip_prefix("oauth/")
        .unwrap_or(&provider.oauth.key);
    // `kimi-code` is the credential scope the Kimi CLI stores file logins
    // under, also for a scope-specific key when signing in to another region.
    if provider.oauth.storage != "file"
        || !key.starts_with("kimi-code")
        || key.len() > 128
        || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return None;
    }
    let credential: Credential = serde_json::from_slice(&read(&format!("{key}.json"))?).ok()?;
    Some((provider, credential))
}

/// Validate a private Kimi file login using the caller's directory-relative reader.
pub fn kimi_file_login(
    config: &[u8],
    read: impl FnOnce(&str) -> Option<Vec<u8>>,
    managed: &str,
) -> bool {
    parse_oauth(config, read, managed).is_some_and(|(_, c)| c.signed_in())
}

impl Credential {
    fn signed_in(&self) -> bool {
        !self.access_token.trim().is_empty() || !self.refresh_token.trim().is_empty()
    }
}

pub(crate) fn signed_in(home: &Path, managed: &str) -> bool {
    saved_oauth(home, managed).is_some_and(|(_, c)| c.signed_in())
}

fn usage_base(provider: &Provider, kimi: &KimiUsage) -> Result<String, String> {
    kimi.origin(
        provider.base_url.as_deref(),
        provider.oauth.oauth_host.as_deref(),
    )
    .map_err(|_| "Kimi usage requires a first-party managed provider".into())
}

struct Login {
    client: reqwest::Client,
    base: String,
    token: String,
}

impl Login {
    async fn load(src: &Sources) -> Result<Self, String> {
        let kimi = src
            .kimi
            .as_ref()
            .ok_or("configure [usage.kimi] to collect Kimi usage")?;
        let home = src.credentials.kimi.clone().ok_or("no Kimi home")?;
        let managed = kimi.managed.clone();
        let (provider, credential) =
            blocking(move || saved_oauth(&home, &managed).ok_or_else(|| "not signed in".into()))
                .await?;
        let base = usage_base(&provider, kimi)?;
        if credential.access_token.trim().is_empty() {
            return Err("no saved Kimi access token".into());
        }
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = reqwest::Client::builder()
            .timeout(src.timeout.min(Duration::from_secs(8)))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|_| "cannot initialize Kimi usage client")?;
        Ok(Self {
            client,
            base,
            token: credential.access_token,
        })
    }

    async fn get(&self, route: &str) -> Result<Value, String> {
        let mut response = self
            .client
            .get(format!("{}/{route}", self.base))
            .bearer_auth(&self.token)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|_| "Kimi usage request failed")?;
        if !response.status().is_success() {
            return Err(format!(
                "Kimi usage request returned HTTP {}",
                response.status().as_u16()
            ));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "Kimi usage response failed")?
        {
            if bytes.len() + chunk.len() > 256 * 1024 {
                return Err("Kimi usage response exceeded 256 KiB".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| "malformed Kimi usage response".into())
    }
}

fn account(profile: &Value) -> Result<String, String> {
    let id = profile["user_id"]
        .as_str()
        .filter(|id| !id.trim().is_empty() && id.len() <= 256)
        .ok_or("Kimi profile has no account id")?;
    Ok(account_fingerprint(id))
}

fn limits(result: &Value) -> Vec<UsageBucket> {
    let usages = &result["usages"];
    [
        ("limit_5h", "all", "5h"),
        ("limit_7d", "all", "week"),
        ("limit_month_total", "all", "month"),
        ("limit_month_code", "code", "month"),
    ]
    .into_iter()
    .filter_map(|(key, scope, window)| {
        let entry = &usages[key];
        let ratio = &entry["used_ratio"];
        let used = ratio.as_f64().or_else(|| ratio.as_str()?.parse().ok())?;
        used.is_finite().then(|| UsageBucket {
            scope: scope.into(),
            window: window.into(),
            used_pct: used.clamp(0.0, 1.0) * 100.0,
            resets_at: entry["reset_time"]
                .as_str()
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|t| utc_stamp(t.with_timezone(&Utc))),
        })
    })
    .collect()
}

pub(crate) async fn fingerprint(src: &Sources) -> Result<String, String> {
    account(&Login::load(src).await?.get("me").await?)
}

pub(crate) async fn collect(src: &Sources, host: &str) -> Result<UsageRecord, String> {
    let login = Login::load(src).await?;
    let (profile, usage) = tokio::try_join!(login.get("me"), login.get("usages"))?;
    let buckets = limits(&usage);
    if buckets.is_empty() {
        return Err("Kimi usage response has no limits".into());
    }
    Ok(record(
        Runtime::Kimi,
        account(&profile)?,
        host,
        None,
        Utc::now(),
        Parsed {
            buckets,
            unparsed: Vec::new(),
        },
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Two synthetic regions: the collector must route only to these.
    fn kimi() -> KimiUsage {
        toml::from_str(
            r#"
managed = "managed:kimi-code"
default_region = "mainland"
[[regions]]
name = "mainland"
base = "https://api.kimi.example.test/coding/v1"
[[regions]]
name = "global"
base = "https://api.kimi-global.example.test/coding/v1"
oauth_host = "https://auth.kimi.example.test"
"#,
        )
        .unwrap()
    }

    #[test]
    fn kimi_usage_maps_windows_without_exposing_profile_fields() {
        let profile = json!({"user_id":"fixture-id", "email":"fixture@example.test"});
        assert_eq!(
            account(&profile).unwrap(),
            account_fingerprint("fixture-id")
        );
        assert!(account(&json!({"email":"fixture@example.test"})).is_err());
        let buckets = limits(&json!({"usages":{
            "limit_5h":{"used_ratio":"0.35","reset_time":"2026-11-30T22:00:00+04:00"},
            "limit_7d":{"used_ratio":1.1},
            "limit_month_code":{"used_ratio":0.2},
            "limit_month_total":{"used_ratio":"NaN"},
            "unknown":{"used_ratio":0.9}
        }}));
        assert_eq!(buckets.len(), 3);
        assert_eq!(buckets[0].window, "5h");
        assert_eq!(buckets[0].used_pct, 35.0);
        assert_eq!(buckets[0].resets_at.as_deref(), Some("20261130T180000Z"));
        assert_eq!(buckets[1].window, "week");
        assert_eq!(buckets[1].used_pct, 100.0);
        assert_eq!(
            (buckets[2].scope.as_str(), buckets[2].window.as_str()),
            ("code", "month")
        );
    }

    #[test]
    fn kimi_usage_routes_global_oauth_without_an_explicit_base_url() {
        for key in ["oauth_host", "oauthHost"] {
            for host in [
                "https://auth.kimi.example.test",
                "https://auth.kimi.example.test/",
            ] {
                let text =
                    format!("[oauth]\nstorage = 'file'\nkey = 'oauth/kimi-code'\n{key} = '{host}'");
                let provider: Provider = toml::from_str(&text).unwrap();
                assert_eq!(
                    usage_base(&provider, &kimi()).unwrap(),
                    "https://api.kimi-global.example.test/coding/v1",
                    "{key} = {host}"
                );
            }
        }
    }

    #[test]
    fn kimi_saved_login_selects_its_file_and_rejects_other_usage_origins() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let config = root.join("config.toml");
        std::fs::write(
            &config,
            r#"
[providers."managed:kimi-code"]
base_url = "https://api.kimi-global.example.test/coding/v1/"
[providers."managed:kimi-code".oauth]
storage = "file"
key = "oauth/kimi-code-env-test"
"#,
        )
        .unwrap();
        let credentials = root.join("credentials");
        std::fs::create_dir(&credentials).unwrap();
        assert!(!signed_in(root, "managed:kimi-code"));
        std::fs::write(
            credentials.join("kimi-code-env-test.json"),
            r#"{"refresh_token":"fixture"}"#,
        )
        .unwrap();
        assert!(signed_in(root, "managed:kimi-code"));
        let (mut p, _) = saved_oauth(root, "managed:kimi-code").unwrap();
        assert_eq!(
            usage_base(&p, &kimi()).unwrap(),
            "https://api.kimi-global.example.test/coding/v1"
        );
        p.base_url = Some("https://api.other.example.test/coding/v1".into());
        assert!(usage_base(&p, &kimi()).is_err());
        assert!(!signed_in(root, "managed:other"));
        let body = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            body.replace("oauth/kimi-code-env-test", "oauth/../kimi-code"),
        )
        .unwrap();
        assert!(!signed_in(root, "managed:kimi-code"));
    }
}
