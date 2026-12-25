//! The figures that the running service follows: `[tester]` of the host file, which is read
//! again before each use, and over its `resources` what the rules document sets.
use super::Settings;
use crate::{
    config::{Builder, Figures},
    driver::figures::{self, Rules},
};
use hgl_ai_kit::settings::{ConfigError, load_from};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Mutex, MutexGuard},
};
use tokio::sync::watch;

/// The figures last read well, and why the host file was refused since.
pub(super) struct InForce {
    pub figures: Figures,
    /// `resources` of the host file.
    resources: Builder,
    /// What the rules document sets in their place, by figure.
    set: Value,
    /// Both together.
    pub rules: Rules,
    pub refused: Option<String>,
}

impl std::fmt::Display for InForce {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.rules, self.figures)
    }
}

pub(super) struct Followed {
    file: Option<PathBuf>,
    /// The host's memory.
    ram: u64,
    /// What of it the start's settings keep for scratch.
    scratch: u64,
    now: Mutex<InForce>,
    /// Told when the host file changed a step figure.
    changed: watch::Sender<()>,
}

impl Followed {
    /// The figures of the start, by the host file alone.
    pub fn new(cfg: &Settings, ram: u64) -> Result<Self, String> {
        cfg.figures.check()?;
        cfg.check_scratch()?;
        let scratch = cfg.scratch_memory();
        let set = json!({});
        let now = InForce {
            figures: cfg.figures.clone(),
            resources: cfg.resources.clone(),
            rules: together(&cfg.resources, &set, ram, scratch)?,
            set,
            refused: None,
        };
        tracing::info!(figures = %now, "settings in force");
        Ok(Self {
            file: cfg.host_file.clone(),
            ram,
            scratch,
            now: Mutex::new(now),
            changed: watch::channel(()).0,
        })
    }

    /// The figures in force. A host file that cannot be read, or that has a
    /// figure out of its range, leaves the last good ones.
    pub fn read(&self) -> MutexGuard<'_, InForce> {
        let mut now = self.now.lock().unwrap();
        let Some(path) = &self.file else {
            return now;
        };
        // All settings, so that a file cut short does not pass for defaults.
        let read = load_from::<Settings>(path, "tester")
            .map_err(|e| match e {
                // The parser goes on to quote the line, whatever it holds.
                ConfigError::Parse { source, .. } => {
                    let text = source.to_string();
                    text.lines().next().unwrap_or_default().to_owned()
                }
                e => e.to_string(),
            })
            .and_then(|s| {
                s.figures.check()?;
                s.check_scratch()?;
                // It must be good alone too, as at a start: the rules document may take
                // back what it sets at any time.
                together(&s.resources, &json!({}), self.ram, self.scratch)?;
                let rules = together(&s.resources, &now.set, self.ram, self.scratch)?;
                Ok((s, rules))
            });
        match read {
            Ok((s, rules)) => {
                if s.figures != now.figures || rules != now.rules {
                    let from = now.to_string();
                    let steps = rules != now.rules;
                    (now.figures, now.rules) = (s.figures, rules);
                    tracing::info!(%from, to = %*now, "settings changed");
                    if steps {
                        self.changed.send_replace(());
                    }
                }
                now.resources = s.resources;
                now.refused = None;
            }
            Err(e) => {
                let e = crate::redact::single_line(&e, crate::client::summary::HUB_MESSAGE);
                if now.refused.as_ref() != Some(&e) {
                    tracing::warn!(why = %e, in_force = %*now, "settings refused");
                    now.refused = Some(e);
                }
            }
        }
        now
    }

    /// Put `set` in the place of the host file's step figures. A bad set changes nothing.
    pub fn set(&self, set: Value) -> Result<(), String> {
        let mut now = self.read();
        let both = figures::over(&now.resources, &set)?;
        now.rules = Rules::new(&both, self.ram)?.without(self.scratch)?;
        now.set = set;
        Ok(())
    }

    pub fn changes(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }
}

/// The step figures of the host file with those of `set` in their place, and the pool
/// without the memory for `scratch`.
fn together(file: &Builder, set: &Value, ram: u64, scratch: u64) -> Result<Rules, String> {
    figures::over(file, set)
        .and_then(|both| Rules::new(&both, ram))
        .map_err(|e| format!("resources.{e}"))
        .and_then(|rules| rules.without(scratch))
}
