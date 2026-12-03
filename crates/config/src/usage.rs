//! `[usage]`: subscription-usage collector settings (PROTO-23, PROTO-24).
//!
//! The collector only calls providers through origins named here. A saved
//! login whose base is not a configured region is not used; a login without a
//! base (or with an unrecognized OAuth host) uses the configured default region.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Usage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kimi: Option<KimiUsage>,
}

impl Usage {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(k) = &self.kimi {
            k.validate()?;
        }
        Ok(())
    }
}

/// The Kimi collector: which managed provider profile of the Kimi CLI is a
/// login, and the trusted regional usage origins its saved profile may name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KimiUsage {
    /// The provider profile Kimi's own CLI writes to its config.toml, for
    /// example `managed:kimi-code`.
    pub managed: String,
    /// The region used when the saved login names no recognized origin.
    pub default_region: String,
    /// Trusted regional usage origins, one per region.
    pub regions: Vec<KimiRegion>,
}

/// One regional Kimi usage origin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KimiRegion {
    pub name: String,
    /// The coding API base whose routes the collector calls.
    pub base: String,
    /// The OAuth host a regional login may carry instead of a base.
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
            return Err("[usage.kimi] managed must name a Kimi CLI provider profile".into());
        }
        if self.regions.is_empty() {
            return Err("[usage.kimi] regions must list at least one trusted region".into());
        }
        let mut names = Vec::new();
        let mut bases = Vec::new();
        for r in &self.regions {
            if r.name.trim().is_empty() || r.name.chars().any(char::is_whitespace) {
                return Err("[usage.kimi] region names must be non-empty single words".into());
            }
            https_origin(&r.base, true)
                .map_err(|e| format!("[usage.kimi] region {} base: {e}", r.name))?;
            if let Some(h) = &r.oauth_host {
                https_origin(h, false)
                    .map_err(|e| format!("[usage.kimi] region {} oauth_host: {e}", r.name))?;
            }
            names.push(r.name.as_str());
            bases.push(r.base.trim_end_matches('/'));
        }
        for (i, n) in names.iter().enumerate() {
            if names[i + 1..].contains(n) {
                return Err(format!("[usage.kimi] duplicate region name {n}"));
            }
        }
        for (i, b) in bases.iter().enumerate() {
            if bases[i + 1..].contains(b) {
                return Err(format!("[usage.kimi] duplicate region base {b}"));
            }
        }
        if !names.iter().any(|n| *n == self.default_region) {
            return Err(format!(
                "[usage.kimi] default_region {} is not a configured region",
                self.default_region
            ));
        }
        Ok(())
    }
}

/// A secure origin check: `https://host[:port]`, optionally with a path. No
/// userinfo, query or fragment, and no trailing slash is kept.
pub(crate) fn https_origin(s: &str, allow_path: bool) -> Result<(), String> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
