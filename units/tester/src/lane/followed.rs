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
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicU32, Ordering},
    },
};
use tokio::sync::watch;

/// The figures last read well, and why the host file was refused since.
pub(super) struct InForce {
    /// Host figures with overrides applied.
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
    has_scratch: bool,
    startup_scratch_gib: u32,
    /// The size of the disk in memory that is mounted there, whoever made it.
    mounted_scratch_gib: AtomicU32,
    now: Mutex<InForce>,
    /// Told when effective figures change after a host-file edit.
    changed: watch::Sender<()>,
    progress_rate: watch::Sender<u32>,
    cpu_weight: watch::Sender<u32>,
}

impl Followed {
    /// The figures of the start, by the host file alone.
    pub fn new(cfg: &Settings, ram: u64, processors: usize) -> Result<Self, String> {
        cfg.figures.check()?;
        cfg.check_scratch()?;
        let has_scratch = cfg.scratch.is_some();
        let startup_scratch_gib = cfg.figures.scratch_memory_gib;
        let scratch = scratch_bytes(has_scratch, startup_scratch_gib);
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
            has_scratch,
            startup_scratch_gib,
            mounted_scratch_gib: AtomicU32::new(0),
            now: Mutex::new(now),
            changed: watch::channel(()).0,
            progress_rate: watch::channel(cfg.figures.progress_per_minute).0,
            cpu_weight: watch::channel(cfg.figures.cpu_weight).0,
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
                // Keep the startup reservation as the fallback for the configured device.
                let mut s = s;
                s.figures.scratch_memory_gib = self.startup_scratch_gib;
                self.effective(&s.figures, &s.resources, &json!({}))?;
                let (figures, rules) = self.effective(&s.figures, &s.resources, &now.set)?;
                Ok((s, figures, rules))
            });
        match read {
            Ok((s, figures, rules)) => {
                if figures != now.figures || rules != now.rules {
                    let from = now.to_string();
                    self.publish(&mut now, figures, rules);
                    self.changed.send_replace(());
                    tracing::info!(%from, to = %*now, "settings changed");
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
        let (figures, rules) = self.effective(&now.host_figures, &now.resources, &set)?;
        self.publish(&mut now, figures, rules);
        now.set = set;
        Ok(())
    }

    /// The scratch is a disk in memory of `gib`, which no smaller figure makes smaller.
    pub fn mounted(&self, gib: u32) -> Result<(), String> {
        let mut now = self.read();
        self.mounted_scratch_gib.store(gib, Ordering::Relaxed);
        let (figures, rules) = self.effective(&now.host_figures, &now.resources, &now.set)?;
        if figures != now.figures {
            self.publish(&mut now, figures, rules);
            self.changed.send_replace(());
            tracing::info!(gib, in_force = %*now, "the scratch disk in memory is larger than set");
        }
        Ok(())
    }

    fn effective(
        &self,
        file: &Figures,
        resources: &Builder,
        set: &Value,
    ) -> Result<(Figures, Rules), String> {
        let mut figures = figures::over_figures(file, set)?;
        // On macOS the startup RAM disk may still occupy its original reservation.
        if cfg!(target_os = "macos") && self.has_scratch {
            figures.scratch_memory_gib = figures.scratch_memory_gib.max(self.startup_scratch_gib);
        }
        let mounted = self.mounted_scratch_gib.load(Ordering::Relaxed);
        figures.scratch_memory_gib = figures.scratch_memory_gib.max(mounted);
        let scratch = scratch_bytes(self.has_scratch, figures.scratch_memory_gib);
        let rules = together(resources, set, self.ram, scratch, self.processors)?;
        Ok((figures, rules))
    }

    fn publish(&self, now: &mut InForce, figures: Figures, rules: Rules) {
        (now.figures, now.rules) = (figures, rules);
        self.progress_rate.send_if_modified(|rate| {
            let changed = *rate != now.figures.progress_per_minute;
            *rate = now.figures.progress_per_minute;
            changed
        });
        self.cpu_weight.send_if_modified(|weight| {
            let changed = *weight != now.figures.cpu_weight;
            *weight = now.figures.cpu_weight;
            changed
        });
    }

    #[cfg(any(unix, test))]
    pub fn cpu_weight(&self) -> watch::Receiver<u32> {
        self.cpu_weight.subscribe()
    }

    pub fn progress_rate(&self) -> watch::Receiver<u32> {
        self.progress_rate.subscribe()
    }

    pub fn changes(&self) -> watch::Receiver<()> {
        self.changed.subscribe()
    }
}

fn scratch_bytes(configured: bool, gib: u32) -> u64 {
    if configured { u64::from(gib) << 30 } else { 0 }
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
    fn operating_rules_change_and_remove_overrides_together() {
        let (_dir, _path, followed) = setup();
        let mut rate = followed.progress_rate();
        let mut weight = followed.cpu_weight();
        let section = json!({
            "artifact_tries":{"test-a":8},
            "cpu_weight":{"test-a":80},
            "progress_per_minute":{"test-a":12},
            "scratch_free_gib":{"test-a":9},
            "step_poll_ms":{"test-a":200},
            "queue_stall_seconds":{"test-a":13},
            "reuse_seconds":{"test-a":17},
            "failed_lines":{"test-a":50}
        });
        let (set, unknown) = figures::of_host(Some(&section), "test-a").unwrap();
        assert!(unknown.is_empty());
        followed.set(set).unwrap();
        assert_eq!(*rate.borrow_and_update(), 12);
        assert_eq!(*weight.borrow_and_update(), 80);

        let bad = json!({"artifact_tries":9,"step_poll_ms":99,"progress_per_minute":1});
        assert!(followed.set(bad).is_err());
        assert!(!weight.has_changed().unwrap());
        {
            let now = followed.read();
            assert_eq!(now.figures.artifact_tries, 8);
            assert_eq!(now.figures.cpu_weight, 80);
            assert_eq!(now.figures.scratch_free_gib, 9);
            assert_eq!(now.figures.queue_stall_seconds, 13);
            assert_eq!(now.figures.reuse_seconds, 17);
            assert_eq!(now.figures.failed.failed_lines, 50);
            assert_eq!(now.rules.report()["step_poll_ms"], 200);
        }

        followed.set(json!({})).unwrap();
        assert_eq!(*rate.borrow_and_update(), 4);
        let now = followed.read();
        assert_eq!(now.figures.artifact_tries, 5);
        assert_eq!(now.figures.queue_stall_seconds, 180);
        assert_eq!(now.rules.report()["step_poll_ms"], 1000);
    }

    #[test]
    fn scratch_reservation_changes_the_pool_and_cannot_exhaust_it() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = serde_json::from_value(json!({
            "host":"test-a", "root":dir.path(), "scratch":dir.path(),
        }))
        .unwrap();
        let followed = Followed::new(&cfg, RAM, 8).unwrap();
        let total = followed.read().rules.total;
        followed.set(json!({"scratch_memory_gib":4})).unwrap();
        assert_eq!(followed.read().rules.total, total - (4 << 30));
        assert!(followed.set(json!({"scratch_memory_gib":128})).is_err());
        assert_eq!(followed.read().rules.total, total - (4 << 30));
        followed.set(json!({})).unwrap();
        assert_eq!(followed.read().rules.total, total);
    }

    /// Neither the host file nor the rules can count less than the disk takes (hgl-ai#8186).
    #[test]
    fn a_mounted_disk_keeps_its_size_off_the_pool() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = serde_json::from_value(json!({
            "host":"test-a", "root":dir.path(), "scratch":dir.path(), "scratch_memory_gib":1,
        }))
        .unwrap();
        let followed = Followed::new(&cfg, RAM, 8).unwrap();
        let total = followed.read().rules.total;
        followed.mounted(8).unwrap();
        assert_eq!(followed.read().rules.total, total - (7 << 30));
        followed.set(json!({"scratch_memory_gib":2})).unwrap();
        assert_eq!(followed.read().rules.total, total - (7 << 30));
        followed.set(json!({"scratch_memory_gib":9})).unwrap();
        assert_eq!(followed.read().rules.total, total - (8 << 30));
        assert!(followed.mounted(128).is_err());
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
