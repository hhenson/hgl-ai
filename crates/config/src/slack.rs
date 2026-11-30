use serde::{Deserialize, Serialize};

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
        hgl_ai_proto::check_handle(&self.handle).map_err(|e| format!("[slack] handle: {e}"))
    }
}

/// A message link returned by Slack, safe to put in a console link.
pub fn valid_permalink(link: &str) -> bool {
    let Some((host, path)) = link
        .strip_prefix("https://")
        .and_then(|url| url.split_once('/'))
    else {
        return false;
    };
    host.ends_with(".slack.com")
        && host
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-'))
        && path.starts_with("archives/")
        && !path.chars().any(char::is_whitespace)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn design_channel_is_optional_and_distinct_from_both_other_channels() {
        let base =
            "team='TQA'\nchannel='CQA'\nstatus_channel='CSTATUS'\nuser='UOWNER'\nhandle='Owner'";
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
}
