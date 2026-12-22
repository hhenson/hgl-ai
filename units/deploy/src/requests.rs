//! `[deploy.requests]` of the host file: how long a request waits, and how many
//! ended ones are listed. The service reads them again on each tick.
use super::*;
use hgl_ai_kit::settings::{ConfigError, load_from, parse_duration};
use std::path::Path;

/// The values in force. The set keeps them, so deploy status shows them and a
/// restart beside a bad file still has the last good ones.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Requests {
    /// A roll that waits this long for its proof or its host is given up.
    pub wait: String,
    /// Requests listed in deploy status after they ended without their roll.
    /// The oldest go sooner where the set has no room. See `trim_closed`.
    pub closed: usize,
}

impl Default for Requests {
    fn default() -> Self {
        Self {
            wait: "24h".into(),
            closed: 32,
        }
    }
}

impl Requests {
    /// `None` for a wait that `check` refuses.
    pub(crate) fn wait(&self) -> Option<chrono::Duration> {
        let wait = chrono::Duration::from_std(parse_duration(&self.wait)?).ok()?;
        (wait > chrono::Duration::zero()).then_some(wait)
    }

    fn check(self) -> std::result::Result<Self, String> {
        if self.wait().is_none() {
            return Err("requests.wait must be a time above 0, such as 90m or 24h".into());
        }
        Ok(self)
    }

    /// A figure that is left out has its default. The error quotes no line of
    /// the file, as deploy status shows it.
    fn read(host_file: &Path) -> std::result::Result<Self, String> {
        #[derive(Deserialize)]
        struct Table {
            #[serde(default)]
            requests: Requests,
        }
        let table: Table = load_from(host_file, "deploy").map_err(|e| match e {
            ConfigError::Parse { source, .. } | ConfigError::Table { source, .. } => {
                source.message().replace('\n', ", ")
            }
            ConfigError::Read { source, .. } => format!("cannot read the host file: {source}"),
            other => other.to_string(),
        })?;
        table.requests.check()
    }
}

impl Plan {
    /// Put the host file's figures in force, or keep the last good ones and
    /// say in deploy status why.
    pub(crate) fn take_settings(&mut self, host_file: &Path) {
        match Requests::read(host_file) {
            Ok(requests) => {
                self.requests = requests;
                self.settings_error = None;
            }
            Err(e) => {
                if self.settings_error.as_ref() != Some(&e) {
                    tracing::warn!(error = %e, "bad deploy settings, the last good ones stay");
                }
                self.settings_error = Some(e);
            }
        }
        self.trim_closed();
    }
}
