//! Kimi usage collection: moved from v2 `crates/usage/src/kimi.rs` and
//! `crates/config/src/usage.rs` (`KimiUsage`, `KimiRegion`, `https_origin`,
//! `usage_base`, `account`, `limits`).
//!
//! Requests go only to the trusted regional origins named in `[seat-kimi.usage]`
//! (hgl-ai#850). A saved login whose base is not a configured region is not used;
//! a login without a base (or with an unrecognized OAuth host) uses the configured
//! default region.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_kit::adaptor::stamp::account_fingerprint;
use hgl_ai_kit::clock::utc_stamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpStream;

use super::auth::{self, Provider};

/// Maximum response header size accepted from a usage endpoint.
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Maximum response body size accepted from a usage endpoint (v2: 256 KiB).
const MAX_BODY_BYTES: usize = 256 * 1024;

/// The Kimi collector settings: which managed provider profile of the Kimi CLI
/// is a login, and the trusted regional usage origins its saved profile may name.
/// Moved from v2 `crates/config/src/usage.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KimiUsage {
    /// The provider profile Kimi's own CLI writes to its config.toml, for
    /// example `managed:kimi-code`.
    /// setting: required | file | rights: trusted code or destination
    pub managed: String,
    /// The region used when the saved login names no recognized origin.
    /// setting: required | file | rights: trusted code or destination
    pub default_region: String,
    /// Trusted regional usage origins, one per region.
    /// setting: required | file | rights: trusted code or destination
    pub regions: Vec<KimiRegion>,
}

/// One regional Kimi usage origin (v2 `crates/config/src/usage.rs`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KimiRegion {
    /// setting: required | file | rights: trusted code or destination
    pub name: String,
    /// The coding API base whose routes the collector calls.
    /// setting: required | file | rights: trusted code or destination
    pub base: String,
    /// The OAuth host a regional login may carry instead of a base.
    /// setting: none | file | rights: trusted code or destination
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_host: Option<String>,
}

impl KimiUsage {
    /// The API base the collector calls for a saved provider profile, or why
    /// not. `base_url` and `oauth_host` are the values the Kimi CLI saved;
    /// the request goes to the matching configured region and never anywhere
    /// else. Without either value the default region is used.
    pub fn origin(
        &self,
        base_url: Option<&str>,
        oauth_host: Option<&str>,
    ) -> Result<String, String> {
        fn trim(s: &str) -> &str {
            s.trim_end_matches('/')
        }
        if let Some(base) = base_url.map(trim) {
            return self
                .regions
                .iter()
                .find(|r| trim(&r.base) == base)
                .map(|r| trim(&r.base).to_string())
                .ok_or_else(|| "Kimi usage origin is not a configured region".to_string());
        }
        if let Some(host) = oauth_host.map(trim)
            && let Some(r) = self
                .regions
                .iter()
                .find(|r| r.oauth_host.as_deref().map(trim) == Some(host))
        {
            return Ok(trim(&r.base).to_string());
        }
        self.regions
            .iter()
            .find(|r| r.name == self.default_region)
            .map(|r| trim(&r.base).to_string())
            .ok_or_else(|| "Kimi usage default region is not configured".to_string())
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.managed.trim().is_empty() || self.managed.chars().any(char::is_whitespace) {
            return Err("[seat-kimi.usage] managed must name a Kimi CLI provider profile".into());
        }
        if self.regions.is_empty() {
            return Err("[seat-kimi.usage] regions must list at least one trusted region".into());
        }
        let mut names = Vec::new();
        let mut bases = Vec::new();
        for r in &self.regions {
            if r.name.trim().is_empty() || r.name.chars().any(char::is_whitespace) {
                return Err("[seat-kimi.usage] region names must be non-empty single words".into());
            }
            https_origin(&r.base, true)
                .map_err(|e| format!("[seat-kimi.usage] region {} base: {e}", r.name))?;
            if let Some(h) = &r.oauth_host {
                https_origin(h, false)
                    .map_err(|e| format!("[seat-kimi.usage] region {} oauth_host: {e}", r.name))?;
            }
            names.push(r.name.as_str());
            bases.push(r.base.trim_end_matches('/'));
        }
        for (i, n) in names.iter().enumerate() {
            if names[i + 1..].contains(n) {
                return Err(format!("[seat-kimi.usage] duplicate region name {n}"));
            }
        }
        for (i, b) in bases.iter().enumerate() {
            if bases[i + 1..].contains(b) {
                return Err(format!("[seat-kimi.usage] duplicate region base {b}"));
            }
        }
        if !names.iter().any(|n| *n == self.default_region) {
            return Err(format!(
                "[seat-kimi.usage] default_region {} is not a configured region",
                self.default_region
            ));
        }
        Ok(())
    }
}

/// A secure origin check: `https://host[:port]`, optionally with a path. No
/// userinfo, query or fragment. Moved from v2 `crates/config/src/usage.rs`.
pub fn https_origin(s: &str, allow_path: bool) -> Result<(), String> {
    if s.chars().any(char::is_whitespace) || s.contains(['@', '?', '#']) {
        return Err("expected an https origin".into());
    }
    let rest = s
        .strip_prefix("https://")
        .ok_or("expected an https origin")?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if host.is_empty() || host.ends_with(':') {
        return Err("expected an https origin".into());
    }
    let (name, port) = host.split_once(':').unwrap_or((host, ""));
    if name.is_empty()
        || name.starts_with('.')
        || name.ends_with('.')
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        || (!port.is_empty() && (port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit())))
    {
        return Err("expected an https origin".into());
    }
    if !allow_path && !path.is_empty() {
        return Err("expected an https origin without a path".into());
    }
    Ok(())
}

/// v2's `UsageBucket`: one limit of a login.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageBucket {
    pub scope: String,
    pub window: String,
    pub used_pct: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
}

/// v2's `UsageRecord`, as `collect` returns it, with the login's name (cmd.seat.usage.v1).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageRecord {
    pub runtime: &'static str,
    pub account: String,
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub observed_at: String,
    pub collected_at: String,
    pub source_age_s: u64,
    pub buckets: Vec<UsageBucket>,
    pub exhaustion: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_reached: Option<String>,
    pub unparsed: Vec<String>,
    pub login: String,
}

/// Why a collection gave no record: v2's `Collected::Skipped` reason, with a code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub why: String,
    pub code: Option<&'static str>,
}

impl Skipped {
    pub fn new(why: impl Into<String>) -> Self {
        let why = why.into();
        let code = match why.as_str() {
            "not signed in" => Some("not-signed-in"),
            "CLI is not installed" => Some("not-installed"),
            _ => None,
        };
        Skipped { why, code }
    }
}

pub(crate) fn usage_base(provider: &Provider, kimi: &KimiUsage) -> Result<String, String> {
    kimi.origin(
        provider.base_url.as_deref(),
        provider.oauth.oauth_host.as_deref(),
    )
    .map_err(|_| "Kimi usage requires a first-party managed provider".into())
}

pub(crate) fn account(profile: &Value) -> Result<String, String> {
    let id = profile["user_id"]
        .as_str()
        .filter(|id| !id.trim().is_empty() && id.len() <= 256)
        .ok_or("Kimi profile has no account id")?;
    Ok(account_fingerprint(id))
}

/// Moved from v2 `crates/usage/src/kimi.rs`.
pub fn limits(result: &Value) -> Vec<UsageBucket> {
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

/// What the vendor says of the sign-in that a request had.
const UNAUTHORIZED: &str = "Kimi usage request returned HTTP 401";

fn timeout(cfg: &super::Config) -> Duration {
    cfg.usage_timeout().min(Duration::from_secs(8))
}

/// Collect Kimi usage from the configured trusted region endpoints (`/me`, `/usages`).
/// `refused`: the vendor would not renew the sign-in, so one that it does not take now is
/// none.
pub async fn collect(
    cfg: &super::Config,
    login: &str,
    refused: bool,
) -> Result<UsageRecord, Skipped> {
    let native = cfg.home.join(auth::NATIVE);
    let (provider, _, credential) = auth::saved_oauth(&native, cfg.managed())
        .filter(|(_, _, c)| c.signed_in())
        .ok_or_else(|| Skipped::new("not signed in"))?;
    let kimi = cfg
        .usage
        .as_ref()
        .ok_or_else(|| Skipped::new("configure [seat-kimi.usage] to collect Kimi usage"))?;
    let base = usage_base(&provider, kimi).map_err(Skipped::new)?;
    if credential.access_token.trim().is_empty() {
        return Err(Skipped::new("no saved Kimi access token"));
    }
    let timeout = timeout(cfg);
    let token = credential.access_token;
    let get = |route: &'static str| {
        let base = base.clone();
        let token = token.clone();
        Box::pin(async move { tls_get_json(&base, route, &token, timeout).await })
            as Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>
    };
    collect_with(&cfg.host, login, (cfg.clock)(), get)
        .await
        .map_err(|why| match why.as_str() {
            UNAUTHORIZED if refused => Skipped::new("not signed in"),
            _ => Skipped::new(why),
        })
}

/// The fingerprint of the account of `token`, asked where the login with the configuration
/// `config` belongs.
pub(super) async fn account_of(
    cfg: &super::Config,
    config: &[u8],
    token: &str,
) -> Result<String, String> {
    let kimi = cfg.usage.as_ref().ok_or("no [seat-kimi.usage] regions")?;
    let provider = auth::provider(config, cfg.managed()).ok_or("no provider of the login")?;
    let base = usage_base(&provider, kimi)?;
    account(&tls_get_json(&base, "me", token, timeout(cfg)).await?)
}

async fn collect_with<F>(
    host: &str,
    login: &str,
    now: DateTime<Utc>,
    get: F,
) -> Result<UsageRecord, String>
where
    F: Fn(&'static str) -> Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>,
{
    let (profile, usage) = tokio::try_join!(get("me"), get("usages"))?;
    let buckets = limits(&usage);
    if buckets.is_empty() {
        return Err("Kimi usage response has no limits".into());
    }
    let stamp = utc_stamp(now);
    Ok(UsageRecord {
        runtime: super::RUNTIME,
        account: account(&profile)?,
        host: host.to_owned(),
        plan: None,
        observed_at: stamp.clone(),
        collected_at: stamp,
        source_age_s: 0,
        buckets,
        exhaustion: Vec::new(),
        limit_reached: None,
        unparsed: Vec::new(),
        login: login.to_owned(),
    })
}

fn parse_https_url(base: &str, route: &str) -> Result<(String, u16, String, String), String> {
    https_origin(base, true).map_err(|_| "invalid Kimi usage origin".to_string())?;
    let rest = base
        .strip_prefix("https://")
        .ok_or("invalid Kimi usage origin")?;
    let (authority, prefix) = rest.split_once('/').unwrap_or((rest, ""));
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (
            h,
            p.parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or("invalid Kimi usage port")?,
        ),
        None => (authority, 443),
    };
    let host_header = if port == 443 {
        host.to_owned()
    } else {
        format!("{host}:{port}")
    };
    let prefix = prefix.trim_end_matches('/');
    let route = route.trim_start_matches('/');
    let path = if prefix.is_empty() {
        format!("/{route}")
    } else {
        format!("/{prefix}/{route}")
    };
    Ok((host.to_owned(), port, host_header, path))
}

async fn tls_get_json(
    base: &str,
    route: &str,
    token: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let (host, port, host_header, path) = parse_https_url(base, route)?;
    let certs = rustls_native_certs::load_native_certs()
        .map_err(|_| "cannot initialize Kimi usage client")?;
    let mut roots = rustls::RootCertStore::empty();
    let (added, _) = roots.add_parsable_certificates(certs);
    if added == 0 {
        return Err("cannot initialize Kimi usage client".into());
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| "cannot initialize Kimi usage client")?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let server_name = rustls::pki_types::ServerName::try_from(host.clone())
        .map_err(|_| "cannot initialize Kimi usage client")?;
    let connector = tokio_rustls::TlsConnector::from(Arc::new(tls_cfg));
    tokio::time::timeout(timeout, async {
        let tcp = TcpStream::connect((host.as_str(), port))
            .await
            .map_err(|_| "Kimi usage request failed".to_string())?;
        let mut tls = connector
            .connect(server_name, tcp)
            .await
            .map_err(|_| "Kimi usage request failed".to_string())?;
        http_get_json(&mut tls, &host_header, &path, token).await
    })
    .await
    .map_err(|_| "Kimi usage request failed".to_string())?
}

async fn http_get_json<S: AsyncRead + AsyncWrite + Unpin>(
    stream: &mut S,
    host_header: &str,
    path: &str,
    token: &str,
) -> Result<Value, String> {
    if [host_header, path, token]
        .iter()
        .any(|s| s.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)))
    {
        return Err("invalid Kimi usage request".into());
    }
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nAuthorization: Bearer {token}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|_| "Kimi usage request failed")?;
    stream
        .flush()
        .await
        .map_err(|_| "Kimi usage request failed")?;

    let mut raw = Vec::new();
    let mut header_end = None;
    let mut chunk = [0u8; 4096];
    while header_end.is_none() {
        let n = stream
            .read(&mut chunk)
            .await
            .map_err(|_| "Kimi usage response failed")?;
        if n == 0 {
            return Err("malformed Kimi usage response".into());
        }
        raw.extend_from_slice(&chunk[..n]);
        header_end = find_header_end(&raw);
        if header_end.unwrap_or(raw.len()) > MAX_HEADER_BYTES {
            return Err("Kimi usage response exceeded 256 KiB".into());
        }
    }
    let end = header_end.expect("header end found");
    let head = std::str::from_utf8(&raw[..end]).map_err(|_| "malformed Kimi usage response")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or("malformed Kimi usage response")?;
    let mut parts = status_line.split_whitespace();
    let proto = parts.next().ok_or("malformed Kimi usage response")?;
    if !proto.starts_with("HTTP/1.") {
        return Err("malformed Kimi usage response".into());
    }
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or("malformed Kimi usage response")?;
    if !(200..300).contains(&status) {
        return Err(format!("Kimi usage request returned HTTP {status}"));
    }

    let mut chunked = false;
    let mut content_length: Option<usize> = None;
    for line in lines {
        let Some((name, val)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("transfer-encoding")
            && val.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = Some(
                val.trim()
                    .parse::<usize>()
                    .map_err(|_| "malformed Kimi usage response")?,
            );
        }
    }

    let mut body = raw.split_off(end + 4);
    if chunked {
        // To the last chunk and no further: the connection can stay open after it, or end
        // without the close that TLS asks for.
        body = loop {
            if let Some(whole) = decode_chunked(&body)? {
                break whole;
            }
            if body.len() > MAX_BODY_BYTES * 2 {
                return Err("Kimi usage response exceeded 256 KiB".into());
            }
            let n = stream
                .read(&mut chunk)
                .await
                .map_err(|_| "Kimi usage response failed")?;
            if n == 0 {
                return Err("malformed Kimi usage response".into());
            }
            body.extend_from_slice(&chunk[..n]);
        };
    } else if let Some(len) = content_length {
        if len > MAX_BODY_BYTES {
            return Err("Kimi usage response exceeded 256 KiB".into());
        }
        while body.len() < len {
            let n = stream
                .read(&mut chunk)
                .await
                .map_err(|_| "Kimi usage response failed")?;
            if n == 0 {
                return Err("Kimi usage response failed".into());
            }
            body.extend_from_slice(&chunk[..n]);
        }
        body.truncate(len);
    } else {
        while body.len() <= MAX_BODY_BYTES {
            let n = stream
                .read(&mut chunk)
                .await
                .map_err(|_| "Kimi usage response failed")?;
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        if body.len() > MAX_BODY_BYTES {
            return Err("Kimi usage response exceeded 256 KiB".into());
        }
    }

    serde_json::from_slice(&body).map_err(|_| "malformed Kimi usage response".into())
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// The content of a chunked body, or `None` while its last chunk is not there.
fn decode_chunked(raw: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let mut out = Vec::new();
    let mut rest = raw;
    loop {
        let Some(pos) = rest.windows(2).position(|w| w == b"\r\n") else {
            return Ok(None);
        };
        let size_line =
            std::str::from_utf8(&rest[..pos]).map_err(|_| "malformed Kimi usage response")?;
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex, 16).map_err(|_| "malformed Kimi usage response")?;
        rest = &rest[pos + 2..];
        if size == 0 {
            // Then come trailers, if any, and an empty line, which ends the message.
            loop {
                match rest.windows(2).position(|w| w == b"\r\n") {
                    Some(0) => return Ok(Some(out)),
                    Some(pos) => rest = &rest[pos + 2..],
                    None => return Ok(None),
                }
            }
        }
        if out.len().saturating_add(size) > MAX_BODY_BYTES {
            return Err("Kimi usage response exceeded 256 KiB".into());
        }
        if rest.len() < size + 2 {
            return Ok(None);
        }
        if &rest[size..size + 2] != b"\r\n" {
            return Err("malformed Kimi usage response".into());
        }
        out.extend_from_slice(&rest[..size]);
        rest = &rest[size + 2..];
    }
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
        use std::os::unix::fs::PermissionsExt as _;
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join(".kimi-code");
        let credentials = root.join("credentials");
        hgl_ai_kit::adaptor::login::private_dir(&credentials).unwrap();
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
        std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(!auth::signed_in(&root, "managed:kimi-code"));
        let cred = credentials.join("kimi-code-env-test.json");
        std::fs::write(&cred, r#"{"refresh_token":"fixture"}"#).unwrap();
        std::fs::set_permissions(&cred, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(auth::signed_in(&root, "managed:kimi-code"));
        let (mut p, _, _) = auth::saved_oauth(&root, "managed:kimi-code").unwrap();
        assert_eq!(
            usage_base(&p, &kimi()).unwrap(),
            "https://api.kimi-global.example.test/coding/v1"
        );
        p.base_url = Some("https://api.other.example.test/coding/v1".into());
        assert!(usage_base(&p, &kimi()).is_err());
        assert!(!auth::signed_in(&root, "managed:other"));
        let body = std::fs::read_to_string(&config).unwrap();
        std::fs::write(
            &config,
            body.replace("oauth/kimi-code-env-test", "oauth/../kimi-code"),
        )
        .unwrap();
        assert!(!auth::signed_in(&root, "managed:kimi-code"));
    }

    #[test]
    fn kimi_origin_uses_only_configured_regions() {
        let k = kimi();
        assert_eq!(
            k.origin(
                Some("https://api.kimi-global.example.test/coding/v1/"),
                None
            )
            .unwrap(),
            "https://api.kimi-global.example.test/coding/v1"
        );
        assert_eq!(
            k.origin(None, Some("https://auth.kimi.example.test/"))
                .unwrap(),
            "https://api.kimi-global.example.test/coding/v1"
        );
        assert_eq!(
            k.origin(None, None).unwrap(),
            "https://api.kimi.example.test/coding/v1"
        );
        assert_eq!(
            k.origin(None, Some("https://auth.other.example.test"))
                .unwrap(),
            "https://api.kimi.example.test/coding/v1"
        );
        assert!(
            k.origin(Some("https://api.other.example.test/coding/v1"), None)
                .is_err()
        );
    }

    #[test]
    fn kimi_usage_validation_rejects_untrusted_shapes() {
        let mut k = kimi();
        assert!(k.validate().is_ok());
        k.default_region = "elsewhere".into();
        assert!(k.validate().is_err());
        k = kimi();
        k.regions[0].base = "http://api.kimi.example.test/coding/v1".into();
        assert!(k.validate().is_err());
        k = kimi();
        k.regions[1].base = k.regions[0].base.clone();
        assert!(k.validate().is_err());
        k = kimi();
        k.regions[1].name = k.regions[0].name.clone();
        assert!(k.validate().is_err());
        k = kimi();
        k.regions[1].oauth_host = Some("https://auth.kimi.example.test/path".into());
        assert!(k.validate().is_err());
        k = kimi();
        k.managed = "".into();
        assert!(k.validate().is_err());
        k = kimi();
        k.regions.clear();
        assert!(k.validate().is_err());
    }

    #[test]
    fn https_origin_shapes() {
        for (s, path, ok) in [
            ("https://api.example.test", false, true),
            ("https://api.example.test:8443/api", true, true),
            ("https://api.example.test/coding/v1", true, true),
            ("https://api.example.test", true, true),
            ("http://api.example.test", true, false),
            ("https://user@api.example.test", true, false),
            ("https://api.example.test?x=1", true, false),
            ("https://api.example.test/path", false, false),
            ("https://.example.test", true, false),
            ("https://api.example.test:", true, false),
            ("https://api.example.test:abc", true, false),
            ("https://", true, false),
        ] {
            assert_eq!(https_origin(s, path).is_ok(), ok, "{s}");
        }
    }

    #[tokio::test]
    async fn http_get_parses_content_length_and_chunked_json() {
        let body = r#"{"user_id":"u1"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let (mut client, mut server) = tokio::io::duplex(4096);
        let srv = tokio::spawn(async move {
            let mut req = [0u8; 512];
            let n = server.read(&mut req).await.unwrap();
            let text = std::str::from_utf8(&req[..n]).unwrap();
            assert!(text.starts_with("GET /coding/v1/me HTTP/1.1\r\n"));
            assert!(text.contains("Authorization: Bearer tok-123\r\n"));
            server.write_all(response.as_bytes()).await.unwrap();
            server.shutdown().await.unwrap();
        });
        let got = http_get_json(
            &mut client,
            "api.kimi.example.test",
            "/coding/v1/me",
            "tok-123",
        )
        .await
        .unwrap();
        srv.await.unwrap();
        assert_eq!(got["user_id"], "u1");

        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n8\r\n{\"usages\r\n5\r\n\":{}}\r\n0\r\n\r\n";
        let (mut client, mut server) = tokio::io::duplex(4096);
        let srv = tokio::spawn(async move {
            let mut req = [0u8; 512];
            let _ = server.read(&mut req).await.unwrap();
            server.write_all(chunked.as_bytes()).await.unwrap();
            server.shutdown().await.unwrap();
        });
        let got = http_get_json(
            &mut client,
            "api.kimi.example.test",
            "/coding/v1/usages",
            "tok",
        )
        .await
        .unwrap();
        srv.await.unwrap();
        assert!(got["usages"].is_object());
    }

    #[tokio::test]
    async fn http_get_rejects_redirects_errors_and_oversized_bodies() {
        for (raw, want) in [
            (
                "HTTP/1.1 302 Found\r\nLocation: https://other.example.test\r\n\r\n",
                "HTTP 302",
            ),
            (
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n",
                "HTTP 401",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 300000\r\n\r\n{}",
                "exceeded 256 KiB",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nnot",
                "malformed",
            ),
        ] {
            let (mut client, mut server) = tokio::io::duplex(4096);
            let raw = raw.to_owned();
            let srv = tokio::spawn(async move {
                let mut req = [0u8; 512];
                let _ = server.read(&mut req).await.unwrap();
                let _ = server.write_all(raw.as_bytes()).await;
                let _ = server.shutdown().await;
            });
            let err = http_get_json(&mut client, "api.kimi.example.test", "/me", "tok")
                .await
                .unwrap_err();
            srv.await.unwrap();
            assert!(err.contains(want), "{err}");
        }
    }

    /// The server keeps the connection open after the last chunk, which comes in two parts.
    #[tokio::test]
    async fn a_chunked_response_ends_with_its_last_chunk() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let answer = async {
            let mut req = [0u8; 512];
            let _ = server.read(&mut req).await.unwrap();
            for part in [
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{",
                "}\r\n0\r\n\r\n",
            ] {
                server.write_all(part.as_bytes()).await.unwrap();
            }
        };
        let (got, ()) = tokio::join!(http_get_json(&mut client, "h", "/me", "tok"), answer);
        assert_eq!(got.unwrap(), json!({}));
        drop(server);
    }

    #[test]
    fn a_chunked_body_ends_with_the_empty_line_after_its_trailers() {
        let whole = "2\r\n{}\r\n0\r\nA: b\r\nC: d\r\n\r\n";
        for cut in 0..whole.len() {
            assert_eq!(decode_chunked(&whole.as_bytes()[..cut]), Ok(None), "{cut}");
        }
        assert_eq!(decode_chunked(whole.as_bytes()), Ok(Some(b"{}".to_vec())));
        assert_eq!(decode_chunked(b"2\r\n{}\r\n0\r\n"), Ok(None));
    }

    #[tokio::test]
    async fn a_head_over_its_limit_is_refused_also_when_it_is_whole() {
        let (mut client, mut server) = tokio::io::duplex(64 * 1024);
        let long = "x".repeat(MAX_HEADER_BYTES);
        let answer = format!("HTTP/1.1 200 OK\r\nX: {long}\r\nContent-Length: 2\r\n\r\n{{}}");
        server.write_all(answer.as_bytes()).await.unwrap();
        let got = http_get_json(&mut client, "h", "/me", "tok").await;
        assert!(got.unwrap_err().contains("exceeded"));
    }

    #[tokio::test]
    async fn collect_builds_usage_record_and_rejects_empty_buckets() {
        let now = DateTime::parse_from_rfc3339("2026-12-26T04:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let record = collect_with("host-a", "kimi-a", now, |route| {
            Box::pin(async move {
                match route {
                    "me" => Ok(json!({"user_id": "kimi-user-1"})),
                    "usages" => Ok(json!({"usages": {
                        "limit_5h": {"used_ratio": 0.25, "reset_time": "2026-12-26T09:00:00Z"},
                        "limit_7d": {"used_ratio": 0.5}
                    }})),
                    _ => Err("unexpected route".into()),
                }
            })
        })
        .await
        .unwrap();
        assert_eq!(record.runtime, "kimi");
        assert_eq!(record.login, "kimi-a");
        assert_eq!(record.account, account_fingerprint("kimi-user-1"));
        assert_eq!(record.buckets.len(), 2);
        assert_eq!(record.buckets[0].used_pct, 25.0);
        assert_eq!(
            record.buckets[0].resets_at.as_deref(),
            Some("20261226T090000Z")
        );

        let err = collect_with("host-a", "kimi-a", now, |route| {
            Box::pin(async move {
                match route {
                    "me" => Ok(json!({"user_id": "kimi-user-1"})),
                    _ => Ok(json!({"usages": {}})),
                }
            })
        })
        .await
        .unwrap_err();
        assert!(err.contains("no limits"), "{err}");
    }
}
