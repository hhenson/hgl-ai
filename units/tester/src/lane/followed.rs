//! The figures that the running service follows: `[tester]` of the host file, which is read
//! again before each use, and over its `resources` what the rules document sets.
use super::Settings;
use crate::{
    config::{Builder, Figures},
    driver::{
        FailurePolicy,
        figures::{self, Rules},
    },
};
use hgl_ai_kit::settings::load_from;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Mutex, MutexGuard},
};
use tokio::sync::watch;

/// The figures last read well, and why the host file was refused since.
pub(super) struct InForce {
    /// `[tester]` of the host file with `after_failure` and `after_failure_minutes`
    /// from `set` in their place.
    pub figures: Figures,
    /// `[tester]` of the host file alone, before `set`.
    host_figures: Figures,
    /// `resources` of the host file.
    resources: Builder,
    /// What the rules document sets in their place, by figure.
    set: Value,
    /// Both together.
    pub rules: Rules,
    pub refused: Option<String>,
}

impl InForce {
    pub fn after_failure_policy(&self) -> FailurePolicy {
        FailurePolicy {
            mode: self.figures.after_failure,
            minutes: self.figures.after_failure_minutes,
        }
    }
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
    pub(super) processors: usize,
    /// What of it the start's settings keep for scratch.
    scratch: u64,
    now: Mutex<InForce>,
    /// Told when the host file changed a step figure or the CPU weight.
    changed: watch::Sender<()>,
    progress_rate: watch::Sender<u32>,
}

impl Followed {
    /// The figures of the start, by the host file alone.
    pub fn new(cfg: &Settings, ram: u64, processors: usize) -> Result<Self, String> {
        cfg.figures.check()?;
        cfg.check_scratch()?;
        let scratch = cfg.scratch_memory();
        let set = json!({});
        let now = InForce {
            figures: cfg.figures.clone(),
            host_figures: cfg.figures.clone(),
            resources: cfg.resources.clone(),
            rules: together(&cfg.resources, &set, ram, scratch, processors)?,
            set,
            refused: None,
        };
        tracing::info!(figures = %now, "settings in force");
        Ok(Self {
            file: cfg.host_file.clone(),
            ram,
            processors,
            scratch,
            now: Mutex::new(now),
            changed: watch::channel(()).0,
            progress_rate: watch::channel(cfg.figures.progress_per_minute).0,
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
            .map_err(|e| e.to_string())
            .and_then(|s| {
                s.figures.check()?;
                s.check_scratch()?;
                // It must be good alone too, as at a start: the rules document may take
                // back what it sets at any time.
                together(
                    &s.resources,
                    &json!({}),
                    self.ram,
                    self.scratch,
                    self.processors,
                )?;
                let rules = together(
                    &s.resources,
                    &now.set,
                    self.ram,
                    self.scratch,
                    self.processors,
                )?;
                let figures = figures::over_figures(&s.figures, &now.set)?;
                Ok((s, figures, rules))
            });
        match read {
            Ok((s, figures, rules)) => {
                if figures != now.figures || rules != now.rules {
                    let from = now.to_string();
                    let reported = rules != now.rules
                        || figures.cpu_weight != now.figures.cpu_weight
                        || figures.after_failure != now.figures.after_failure
                        || figures.after_failure_minutes != now.figures.after_failure_minutes;
                    (now.figures, now.rules) = (figures, rules);
                    self.progress_rate.send_if_modified(|rate| {
                        if *rate == now.figures.progress_per_minute {
                            return false;
                        }
                        *rate = now.figures.progress_per_minute;
                        true
                    });
                    tracing::info!(%from, to = %*now, "settings changed");
                    if reported {
                        self.changed.send_replace(());
                    }
                }
                now.host_figures = s.figures;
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

    /// Put `set` in the place of the host file's step and failure figures. A bad set
    /// changes nothing.
    pub fn set(&self, set: Value) -> Result<(), String> {
        let mut now = self.read();
        let rules = together(
            &now.resources,
            &set,
            self.ram,
            self.scratch,
            self.processors,
        )?;
        let figures = figures::over_figures(&now.host_figures, &set)?;
        now.rules = rules;
        now.figures = figures;
        now.set = set;
        Ok(())
    }

    pub fn progress_rate(&self) -> watch::Receiver<u32> {
        self.progress_rate.subscribe()
    }

    pub fn changes(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }
}

/// The step figures of the host file with those of `set` in their place, and the pool
/// without the memory for `scratch`.
fn together(
    file: &Builder,
    set: &Value,
    ram: u64,
    scratch: u64,
    processors: usize,
) -> Result<Rules, String> {
    figures::over(file, set)
        .and_then(|both| {
            let mut rules = Rules::new(&both, ram)?;
            rules.jobs = rules.jobs.min(processors.max(1));
            Ok(rules)
        })
        .map_err(|e| format!("resources.{e}"))
        .and_then(|rules| rules.without(scratch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const RAM: u64 = 128 << 30;
    const SENTINEL: &str = "SECRETMARK";

    fn host_toml(root: &Path, body: &str) -> String {
        format!("[tester]\nhost='test-a'\nroot={root:?}\n{body}")
    }

    fn setup() -> (tempfile::TempDir, PathBuf, Followed) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.toml");
        std::fs::write(&path, host_toml(dir.path(), "artifact_tries = 5\n")).unwrap();
        let mut cfg: Settings = load_from(&path, "tester").unwrap();
        cfg.host_file = Some(path.clone());
        let followed = Followed::new(&cfg, RAM, 8).unwrap();
        (dir, path, followed)
    }

    #[test]
    fn a_bad_live_override_keeps_the_last_good_map() {
        let (_dir, _path, followed) = setup();
        let good = json!({"jobs_by_step":{"suite":1}});
        followed.set(good.clone()).unwrap();
        for bad in [0, 1025] {
            assert!(followed.set(json!({"jobs_by_step":{"suite":bad}})).is_err());
        }
        assert_eq!(
            followed.read().rules.report()["jobs_by_step"],
            good["jobs_by_step"]
        );
    }

    #[test]
    fn a_new_cpu_weight_is_told_and_a_bad_one_changes_nothing() {
        let (dir, path, followed) = setup();
        let mut changes = followed.changes();
        for (weight, force, told) in [(40, 40, true), (0, 40, false), (40, 40, false)] {
            let body = format!("artifact_tries = 5\ncpu_weight = {weight}\n");
            std::fs::write(&path, host_toml(dir.path(), &body)).unwrap();
            assert_eq!(followed.read().figures.cpu_weight, force, "{weight}");
            assert_eq!(changes.has_changed().unwrap(), told, "{weight}");
            changes.mark_unchanged();
        }
    }

    #[test]
    fn progress_rate_follows_valid_host_edits() {
        let (dir, path, followed) = setup();
        let mut updates = followed.progress_rate();
        assert_eq!(*updates.borrow_and_update(), 4);
        for (rate, in_force, changed) in [(12, 12, true), (0, 12, false), (2, 2, true)] {
            let body = format!("progress_per_minute = {rate}\n");
            std::fs::write(&path, host_toml(dir.path(), &body)).unwrap();
            assert_eq!(followed.read().figures.progress_per_minute, in_force);
            assert_eq!(updates.has_changed().unwrap(), changed);
            assert_eq!(*updates.borrow_and_update(), in_force);
        }
    }

    #[test]
    fn parse_error_refusal_omits_raw_file_text() {
        let (_dir, path, followed) = setup();
        for text in [
            format!("[other]\nok = 1\nbroken line {SENTINEL}\n"),
            format!("[other]\nkey = \"{SENTINEL}\nnext = 1\n"),
            format!("[other]\n{SENTINEL} = 1\n{SENTINEL} = 2\n"),
        ] {
            std::fs::write(&path, &text).unwrap();
            let now = followed.read();
            let refused = now.refused.as_deref().expect("parse error refused");
            assert!(refused.starts_with("parsing "), "{refused}");
            assert!(refused.contains("at line "), "{refused}");
            assert!(!refused.contains(SENTINEL), "{text:?}: {refused}");
            assert_eq!(now.figures.artifact_tries, 5);
        }
    }

    #[test]
    fn table_type_mismatch_refusal_omits_field_value() {
        let (dir, path, followed) = setup();
        for body in [
            format!("artifact_tries = {SENTINEL:?}\n"),
            format!("sdk = {SENTINEL:?}\n"),
            format!("[tester.resources]\nconcurrency={SENTINEL:?}\n"),
        ] {
            let text = host_toml(dir.path(), &body);
            std::fs::write(&path, text).unwrap();
            let now = followed.read();
            let refused = now.refused.as_deref().expect("type mismatch refused");
            assert!(refused.starts_with("[tester] of "), "{refused}");
            assert!(refused.contains("a value of the wrong type"), "{refused}");
            assert!(!refused.contains(SENTINEL), "{body:?}: {refused}");
            assert_eq!(now.figures.artifact_tries, 5);
        }

        let valid = host_toml(dir.path(), "artifact_tries = 6\n");
        std::fs::write(&path, valid).unwrap();
        let now = followed.read();
        assert_eq!(now.refused, None);
        assert_eq!(now.figures.artifact_tries, 6);
    }
}
