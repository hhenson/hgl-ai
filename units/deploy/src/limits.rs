//! The unit's figures that an operator can change: `[deploy.requests]` of the
//! host file. The service reads them again on each tick.
use super::*;
use hgl_ai_kit::settings::{ConfigError, load_from, parse_duration};
use std::path::Path;

/// The set has a size limit, so the list of ended requests has one too.
const MOST_CLOSED: usize = 1024;

/// The values in force. The set keeps them, so deploy status shows them and a
/// restart beside a bad file still has the last good ones.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Requests {
    /// A roll that waits this long for its proof or its host is given up.
    pub wait: String,
    /// Requests listed in deploy status after they ended without their roll.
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
        if self.closed > MOST_CLOSED {
            return Err(format!("requests.closed must be at most {MOST_CLOSED}"));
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
