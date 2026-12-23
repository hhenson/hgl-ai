//! The delivery channels of `[[notifier.notify]]` (v2's `Notify` and `SmtpTls`,
//! `crates/config/src/console.rs`).

use serde::Deserialize;

/// How an email channel reaches its SMTP server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SmtpTls {
    /// Plain connection upgraded with STARTTLS (port 587).
    #[default]
    Starttls,
    /// TLS from the first byte (port 465).
    Tls,
    /// No TLS: only for a relay on loopback.
    None,
}

/// One notification channel (OWN-9). A notification is the title, priority and a link.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase", deny_unknown_fields)]
pub enum Notify {
    /// A phone push: POST to an ntfy topic URL.
    Ntfy {
        /// `https://ntfy.example.com/<topic>`
        url: String,
        /// An access token for a protected topic, mode 0600.
        #[serde(default)]
        token_file: Option<String>,
    },
    /// A Slack incoming webhook; the URL is a secret, kept in a file of mode 0600.
    Slack { webhook_file: String },
    /// Email over SMTP: the last resort.
    Email {
        /// `host:port`
        smtp: String,
        #[serde(default)]
        tls: SmtpTls,
        from: String,
        /// v2 defaults to the console users' emails, which this unit does not read.
        to: Vec<String>,
        #[serde(default)]
        user: Option<String>,
        /// The SMTP password, mode 0600.
        #[serde(default)]
        password_file: Option<String>,
    },
}

impl Notify {
    pub fn kind(&self) -> &'static str {
        match self {
            Notify::Ntfy { .. } => "ntfy",
            Notify::Slack { .. } => "slack",
            Notify::Email { .. } => "email",
        }
    }

    /// v2's `Console::validate`, for one channel. The reason quotes no value.
    pub fn check(&self) -> Result<(), &'static str> {
        match self {
            Notify::Ntfy { url, .. }
                if !url.starts_with("https://") && !url.starts_with("http://") =>
            {
                Err("ntfy url: expected http(s)://")
            }
            Notify::Email { smtp, .. } if !smtp.contains(':') => {
                Err("email smtp: expected host:port")
            }
            Notify::Email { to, .. } if to.is_empty() => Err("email: no `to` address"),
            _ => Ok(()),
        }
    }
}
