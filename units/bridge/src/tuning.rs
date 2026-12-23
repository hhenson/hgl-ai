//! The figures of the bridge that a host may set, in `[bridge.tuning]` of its
//! file. They are read again at each beat: a change needs no restart, a value
//! that is not valid leaves the last good ones in force, and the health check
//! `settings` shows those.
use super::*;

const BEAT_S: u32 = 30;

/// Whole seconds, or beats of the bridge's 30 s. None may be 0.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Tuning {
    /// A close that did not run comes again after this.
    pub close_again_s: u32,
    /// The debt of a task that is over, or whose closure waits, is tried
    /// again after this.
    pub debt_retry_s: u32,
    /// A cleared worker's inbox closes after this many beats with no note.
    pub quiet_beats: u32,
    /// A late note for a clearing that is not marked yet is looked at again
    /// after this.
    pub late_note_s: u32,
    /// A control seat's call that the hub did not answer is made again after
    /// this. At most a beat, for the lease ends two beats after a missed one.
    pub hub_retry_s: u32,
    /// Each login is read again after this, or sooner where a guard of the
    /// rules takes only younger figures.
    pub usage_every_s: u32,
    /// But never sooner after a reading than this, also after a turn.
    pub usage_min_s: u32,
    /// How long one command of a seat adaptor may take for a reading.
    pub usage_limit_s: u32,
    /// No model starts under a login that was last read longer ago than this,
    /// or than a guard of the rules takes.
    pub usage_age_s: u32,
    /// How many waiting notes of one worker's inbox stay whole in memory,
    /// replies apart. A later one is read again when a turn takes it.
    pub held_notes: u32,
    /// A note returned at a stop comes again after this, by when the stopping
    /// process no longer pulls it.
    pub return_after_s: u32,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            close_again_s: 30,
            debt_retry_s: 3600,
            quiet_beats: 10,
            late_note_s: 30,
            hub_retry_s: 2,
            usage_every_s: 900,
            usage_min_s: 60,
            usage_limit_s: 300,
            usage_age_s: 3600,
            held_notes: 64,
            return_after_s: 1,
        }
    }
}

impl Tuning {
    fn rows(&self) -> [(&'static str, u32); 11] {
        [
            ("close_again_s", self.close_again_s),
            ("debt_retry_s", self.debt_retry_s),
            ("quiet_beats", self.quiet_beats),
            ("late_note_s", self.late_note_s),
            ("hub_retry_s", self.hub_retry_s),
            ("usage_every_s", self.usage_every_s),
            ("usage_min_s", self.usage_min_s),
            ("usage_limit_s", self.usage_limit_s),
            ("usage_age_s", self.usage_age_s),
            ("held_notes", self.held_notes),
            ("return_after_s", self.return_after_s),
        ]
    }

    pub(super) fn valid(self) -> kit::settings::Result<Self> {
        match self.rows().iter().find(|(_, value)| *value == 0) {
            Some((key, _)) => Err(kit::settings::ConfigError::Invalid(format!(
                "[bridge.tuning] {key} is 0"
            ))),
            None if self.hub_retry_s > BEAT_S => Err(kit::settings::ConfigError::Invalid(format!(
                "[bridge.tuning] hub_retry_s is over {BEAT_S}, the beat"
            ))),
            None => Ok(self),
        }
    }

    pub(super) fn close_again(&self) -> chrono::Duration {
        chrono::Duration::seconds(self.close_again_s.into())
    }

    pub(super) fn debt_retry(&self) -> chrono::Duration {
        chrono::Duration::seconds(self.debt_retry_s.into())
    }

    pub(super) fn return_after(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.return_after_s.into())
    }

    pub(super) fn hub_retry(&self) -> chrono::Duration {
        chrono::Duration::seconds(self.hub_retry_s.into())
    }

    pub(super) fn late_note(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.late_note_s.into())
    }
}

impl std::fmt::Display for Tuning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let rows = self.rows().map(|(key, value)| format!("{key} {value}"));
        f.write_str(&rows.join(", "))
    }
}

/// What the health check shows: the figures in force, and why the file's are
/// not.
#[derive(Clone, Default)]
pub(super) struct Shown(Arc<Mutex<(Tuning, Option<String>)>>);

impl Shown {
    pub fn set(&self, tuning: Tuning, wrong: Option<String>) {
        *self.0.lock().unwrap() = (tuning, wrong);
    }

    pub fn tuning(&self) -> Tuning {
        self.0.lock().unwrap().0
    }

    pub fn check(&self) -> kit::Check {
        let (tuning, wrong) = &*self.0.lock().unwrap();
        match wrong {
            None => kit::Check::ok("settings", tuning.to_string()),
            Some(why) => kit::Check::warn(
                "settings",
                format!("{tuning}, as last read: {why}"),
                "correct [bridge.tuning] in the host file",
            ),
        }
    }
}

impl Bridge {
    /// Take the figures and the logins of the host file as it is now.
    pub(super) fn retune(&mut self) {
        let Some(file) = &self.opts.file else {
            return;
        };
        let wrong = match Options::load_from(file) {
            Ok(opts) => {
                if opts.tuning != self.state.tuning {
                    tracing::info!("the settings in force are now: {}", opts.tuning);
                }
                self.state.tuning = opts.tuning;
                self.opts.logins = opts.logins;
                None
            }
            Err(error) => {
                tracing::warn!("the settings stay as they were: {error}");
                Some(error.to_string())
            }
        };
        self.shown.set(self.state.tuning, wrong);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_health_check_shows_the_figures_in_force() {
        let shown = Shown::default();
        let tuning = Tuning {
            quiet_beats: 3,
            ..Default::default()
        };
        shown.set(tuning, None);
        let line = shown.check().line();
        assert!(
            line.starts_with("ok") && line.contains("quiet_beats 3"),
            "{line}"
        );
        shown.set(tuning, Some("close_again_s is 0".into()));
        let line = shown.check().line();
        assert!(line.starts_with("warn"), "{line}");
        assert!(
            line.contains("quiet_beats 3") && line.contains("close_again_s is 0"),
            "{line}"
        );
    }

    #[test]
    fn a_host_sets_figures_and_a_bad_one_is_refused() {
        let read = |tuning: &str| {
            let text = format!(
                "[bridge]\nhost='one'\nroles='roles'\ndata_dir='d'\ncontracts='c'\n{tuning}"
            );
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("host.toml");
            std::fs::write(&file, text).unwrap();
            Options::load_from(&file).map(|o| o.tuning)
        };
        assert_eq!(read("").unwrap(), Tuning::default());
        let set = read("[bridge.tuning]\nquiet_beats=3\n").unwrap();
        assert_eq!(set.quiet_beats, 3);
        assert_eq!(set.close_again_s, 30);
        for bad in [
            "quiet_beats=0",
            "quiet_beats=-1",
            "quiet_beats='x'",
            "hub_retry_s=0",
            "hub_retry_s=31",
            "quite_beats=3",
        ] {
            assert!(read(&format!("[bridge.tuning]\n{bad}\n")).is_err(), "{bad}");
        }
    }
}
