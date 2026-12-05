use serde::{Deserialize, Serialize};

use crate::usage::https_origin;

pub const BOT_TOKEN_FILE: &str = "slack-bot.token";
pub const APP_TOKEN_FILE: &str = "slack-app.token";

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
    /// in the configuration (hgl-ai#850). Absent keeps the file loading and
    /// `hgl-ai doctor` / `hgl-ai config check` report it missing (hgl-ai#942).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_base: Option<String>,
    /// Trusted workspace permalink origins: each an exact host or a `.suffix`.
    /// An empty list disables message links.
    #[serde(default)]
    pub permalink_origins: Vec<String>,
}

impl Slack {
    pub fn link_key(&self, id: &str) -> String {
        format!("links.{}_{}.{id}", self.team, self.channel)
    }

    pub fn owner_channel(&self, channel: &str) -> bool {
        channel == self.channel || self.design_channel.as_deref() == Some(channel)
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
        hgl_ai_proto::check_handle(&self.handle).map_err(|e| format!("[slack] handle: {e}"))?;
        if let Some(api_base) = &self.api_base {
            https_origin(api_base.trim_end_matches('/'), true)
                .map_err(|e| format!("[slack] api_base: {e}"))?;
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
        // hgl-ai#942: a configuration written before #850 (no `api_base`,
        // no `permalink_origins`) must keep loading; the missing deployment
        // value is reported by doctor / `config check`, not as a parse failure.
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
