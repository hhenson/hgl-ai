//! `[slack]` of the host file. Moved from v2's `crates/config/src/slack.rs`, with
//! `OwnerTimeZone` from `crates/config/src/owner.rs`, `https_origin` from
//! `crates/config/src/usage.rs`, and `check_handle` from `crates/proto/src/note.rs`.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use hgl_ai_kit::clock::parse_stamp;
use hgl_ai_kit::settings::{self, HubSettings};
use serde::{Deserialize, Serialize};
use url::{Host, Url};

pub const BOT_TOKEN_FILE: &str = "slack-bot.token";
pub const APP_TOKEN_FILE: &str = "slack-app.token";

const DEFAULT_ANSWER_SECONDS: u32 = 15;

/// The IANA zone used to display UTC instants to the owner.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OwnerTimeZone(Tz);

impl OwnerTimeZone {
    pub fn is_default(&self) -> bool {
        self.0 == Tz::UTC
    }

    pub fn name(self) -> &'static str {
        self.0.name()
    }

    pub fn date(self, at: DateTime<Utc>) -> NaiveDate {
        at.with_timezone(&self.0).date_naive()
    }

    pub fn format(self, at: DateTime<Utc>) -> String {
        if self.0 == Tz::UTC {
            return at.format("%Y-%m-%d %H:%M UTC").to_string();
        }
        at.with_timezone(&self.0)
            .format("%Y-%m-%d %H:%M %:z")
            .to_string()
    }

    /// Render a compact UTC stamp and leave legacy text as written.
    pub fn stamp(self, stamp: &str) -> String {
        parse_stamp(stamp)
            .map(|at| self.format(at))
            .unwrap_or_else(|| stamp.to_owned())
    }

    /// Localize only the leading stamp, preserving the rest of the line.
    pub fn line(self, line: &str) -> String {
        if let Some((stamp, rest)) = line.split_once(' ')
            && let Some(at) = parse_stamp(stamp)
        {
            return format!("{} {rest}", self.format(at));
        }
        line.to_owned()
    }
}

/// One workspace, an owner account for Q&A and optional design and status channels.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Slack {
    pub team: String,
    pub channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_channel: Option<String>,
    pub user: String,
    pub handle: String,
    /// The Slack API base the adapter calls; a deployment value that must be set
    /// in the configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_base: Option<String>,
    /// Trusted workspace permalink origins: each an exact host or a `.suffix`.
    /// An empty list disables message links.
    #[serde(default)]
    pub permalink_origins: Vec<String>,
    /// The console's origin, without a trailing slash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub console_url: Option<String>,
    /// The owner's timezone for rendered timestamps (defaults to UTC).
    #[serde(default, skip_serializing_if = "OwnerTimeZone::is_default")]
    pub timezone: OwnerTimeZone,
    /// Directory containing the Slack token files; defaults to the host file's directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_dir: Option<String>,
    /// Seconds to wait for unit owner's reply to `req.owner.answer`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_seconds: Option<u32>,
}

impl Slack {
    pub fn link_key(&self, id: &str) -> String {
        format!("doc.slack.links.{}_{}.{id}", self.team, self.channel)
    }

    pub fn owner_channel(&self, channel: &str) -> bool {
        channel == self.channel || self.design_channel.as_deref() == Some(channel)
    }

    pub fn console_origin(&self) -> String {
        self.console_url
            .as_deref()
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_owned()
    }

    pub fn answer_timeout(&self) -> Duration {
        Duration::from_secs(u64::from(
            self.answer_seconds.unwrap_or(DEFAULT_ANSWER_SECONDS),
        ))
    }

    pub fn validate(&self) -> Result<(), String> {
        for (field, value, prefixes) in [
            ("team", self.team.as_str(), "T"),
            ("channel", self.channel.as_str(), "CG"),
            ("user", self.user.as_str(), "UW"),
        ]
        .into_iter()
        .chain(
            self.status_channel
                .as_deref()
                .map(|id| ("status_channel", id, "CG")),
        )
        .chain(
            self.design_channel
                .as_deref()
                .map(|id| ("design_channel", id, "CG")),
        ) {
            let bytes = value.as_bytes();
            if !(2..=32).contains(&bytes.len())
                || !prefixes.as_bytes().contains(&bytes[0])
                || !bytes
                    .iter()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            {
                return Err(format!("[slack] {field} must be a Slack ID"));
            }
        }
        if self.status_channel.as_ref() == Some(&self.channel) {
            return Err("[slack] status_channel must differ from the Q&A channel".into());
        }
        if let Some(design) = &self.design_channel
            && (design == &self.channel || Some(design) == self.status_channel.as_ref())
        {
            return Err(
                "[slack] design_channel must differ from channel and status_channel".into(),
            );
        }
        check_handle(&self.handle).map_err(|e| format!("[slack] handle: {e}"))?;
        if let Some(api_base) = &self.api_base {
            api_origin(api_base.trim_end_matches('/'))
                .map_err(|e| format!("[slack] api_base: {e}"))?;
        }
        if let Some(console_url) = &self.console_url
            && !(console_url.starts_with("https://") || console_url.starts_with("http://"))
        {
            return Err("[slack] console_url must be an http(s) origin".into());
        }
        if let Some(secs) = self.answer_seconds
            && !(1..=120).contains(&secs)
        {
            return Err("[slack] answer_seconds must be from 1 to 120".into());
        }
        for o in &self.permalink_origins {
            let host = o.strip_prefix('.').unwrap_or(o);
            if o.is_empty()
                || o.chars().any(char::is_whitespace)
                || !o
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
                || !host.contains('.')
                || host.starts_with('.')
                || host.ends_with('.')
            {
                return Err(format!(
                    "[slack] permalink_origins entry {o:?} must be a host or a .suffix"
                ));
            }
        }
        Ok(())
    }
}

/// Load `[slack.hub]` and `[slack]` from the host file.
pub fn load_host(path: &Path) -> Result<(HubSettings, Slack)> {
    let mut table: toml::Table = settings::load_from(path, "slack")?;
    let hub_value = table
        .remove("hub")
        .context("missing [slack.hub] in the host file")?;
    let hub: HubSettings = hub_value
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid [slack.hub] in {}", path.display()))?;
    let slack: Slack = toml::Value::Table(table)
        .try_into()
        .map_err(|e: toml::de::Error| {
            anyhow::anyhow!("invalid [slack] in {}: {e}", path.display())
        })?;
    slack.validate().map_err(anyhow::Error::msg)?;
    Ok((hub, slack))
}

/// v2's `check_handle` (`crates/proto/src/note.rs`).
pub fn check_handle(h: &str) -> Result<(), String> {
    let ok = (1..=31).contains(&h.chars().count())
        && h.trim() == h
        && h.chars()
            .all(|c| c.is_alphanumeric() || " -_.'".contains(c));
    if ok {
        return Ok(());
    }
    Err(format!(
        "handle {h:?}: 1 to 31 letters, digits, spaces or -_.' with no space at either end"
    ))
}

/// Accept an `https://host[:port][/path]` origin, or a loopback `http://` origin for a
/// local stand-in. No userinfo, query or fragment.
fn api_origin(s: &str) -> Result<(), String> {
    if s.chars().any(char::is_whitespace) || s.contains(['@', '?', '#']) {
        return Err("expected an https origin".into());
    }
    if let Ok(url) = Url::parse(s)
        && url.scheme() == "http"
        && matches!(
            url.host(),
            Some(Host::Ipv4(ip)) if ip.is_loopback()
        )
    {
        return Ok(());
    }
    https_origin(s, true)
}

/// A secure origin check: `https://host[:port]`, optionally with a path. No
/// userinfo, query or fragment.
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

/// A message link returned by Slack, safe to put in a console link, from one
/// of the configured workspace permalink origins.
pub fn valid_permalink(link: &str, origins: &[String]) -> bool {
    let Some((host, path)) = link
        .strip_prefix("https://")
        .and_then(|url| url.split_once('/'))
    else {
        return false;
    };
    host.bytes()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'))
        && path.starts_with("archives/")
        && !path.chars().any(char::is_whitespace)
        && origins
            .iter()
            .any(|o| host == o.as_str() || (o.starts_with('.') && host.ends_with(o.as_str())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn design_channel_is_optional_and_distinct_from_both_other_channels() {
        let base = "team='TQA'\nchannel='CQA'\nstatus_channel='CSTATUS'\nuser='UOWNER'\nhandle='Owner'\napi_base='https://api.example.test'\npermalink_origins=['.example.test']";
        let legacy: Slack = toml::from_str(base).unwrap();
        assert_eq!(legacy.design_channel, None);
        for (channel, valid) in [
            ("GDESIGN", true),
            ("CQA", false),
            ("CSTATUS", false),
            ("UOTHER", false),
            ("", false),
        ] {
            let cfg: Slack =
                toml::from_str(&format!("{base}\ndesign_channel='{channel}'")).unwrap();
            assert_eq!(cfg.validate().is_ok(), valid);
        }
    }

    #[test]
    fn permalink_comes_only_from_a_configured_workspace_origin() {
        let origins = |list: &str| -> Vec<String> {
            toml::from_str::<Slack>(&format!(
                "team='TQA'\nchannel='CQA'\nuser='UOWNER'\nhandle='Owner'\napi_base='https://api.example.test'\npermalink_origins=[{list}]"
            ))
            .unwrap()
            .permalink_origins
        };
        let two = origins("'fleet-a.example.test', 'fleet-b.example.test'");
        for link in [
            "https://fleet-a.example.test/archives/CQA/p1",
            "https://fleet-b.example.test/archives/CDESIGN/p2",
        ] {
            assert!(valid_permalink(link, &two), "{link}");
        }
        for link in [
            "https://other.example.test/archives/CQA/p1",
            "https://fleet-a.example.test/threads/CQA/p1",
            "http://fleet-a.example.test/archives/CQA/p1",
            "https://fleet-a.example.test/archives/CQA/p 1",
            "https://evil-fleet-a.example.test/archives/CQA/p1",
        ] {
            assert!(!valid_permalink(link, &two), "{link}");
        }
        let suffix = origins("'.example.test'");
        assert!(valid_permalink(
            "https://qa.example.test/archives/CQA/p1",
            &suffix
        ));
        assert!(!valid_permalink(
            "https://example.test/archives/CQA/p1",
            &suffix
        ));
        assert!(!valid_permalink(
            "https://qa.example.test/archives/CQA/p1",
            &origins("")
        ));
    }

    #[test]
    fn pre_850_slack_section_parses_with_defaults() {
        let cfg: Slack =
            toml::from_str("team='TQA'\nchannel='CQA'\nuser='UOWNER'\nhandle='Owner'\n").unwrap();
        assert_eq!(cfg.api_base, None);
        assert!(cfg.permalink_origins.is_empty());
        assert!(cfg.validate().is_ok());
        assert!(!valid_permalink(
            "https://qa.example.test/archives/CQA/p1",
            &cfg.permalink_origins
        ));
    }

    #[test]
    fn slack_destination_validation() {
        let fields = "team='TQA'\nchannel='CQA'\nuser='UOWNER'\nhandle='Owner'\n";
        for (api_base, ok) in [
            ("https://api.example.test", true),
            ("https://api.example.test/api", true),
            ("http://127.0.0.1:9000", true),
            ("http://api.example.test", false),
            ("https://api.example.test?x=1", false),
            ("https://user@api.example.test", false),
        ] {
            let cfg: Result<Slack, _> = toml::from_str(&format!(
                "{fields}api_base='{api_base}'\npermalink_origins=['.example.test']"
            ));
            assert_eq!(cfg.map(|c| c.validate().is_ok()), Ok(ok), "{api_base}");
        }
        for (origins, ok) in [
            ("['.example.test']", true),
            ("[]", true),
            ("['fleet-a.example.test', 'fleet-b.example.test']", true),
            ("['.com']", false),
            ("['single']", false),
            ("['..']", false),
            ("['a b.example.test']", false),
        ] {
            let cfg: Result<Slack, _> = toml::from_str(&format!(
                "{fields}api_base='https://api.example.test'\npermalink_origins={origins}"
            ));
            assert_eq!(cfg.map(|c| c.validate().is_ok()), Ok(ok), "{origins}");
        }
    }
}
