//! The figures of the bridge that a host may set, in `[bridge.tuning]` of its
//! file. They are read again at each beat: a change needs no restart, a value
//! that is not valid leaves the last good ones in force, and the health check
//! `settings` shows those.
use super::*;

/// The bridge's table in the host file.
pub(super) const UNIT: &str = "bridge";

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
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            close_again_s: 30,
            debt_retry_s: 3600,
            quiet_beats: 10,
            late_note_s: 30,
        }
    }
}

impl Tuning {
    fn rows(&self) -> [(&'static str, u32); 4] {
        [
            ("close_again_s", self.close_again_s),
            ("debt_retry_s", self.debt_retry_s),
            ("quiet_beats", self.quiet_beats),
            ("late_note_s", self.late_note_s),
        ]
    }

    pub(super) fn valid(self) -> kit::settings::Result<Self> {
        match self.rows().iter().find(|(_, value)| *value == 0) {
            Some((key, _)) => Err(kit::settings::ConfigError::Invalid(format!(
                "[bridge.tuning] {key} is 0"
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

    /// Take the figures of `file`, or keep those in force. A fault is logged
    /// once, and shown as long as it lasts.
    fn follow(&self, file: &std::path::Path, tuning: &mut Tuning) {
        let wrong = match read(file) {
            Ok(new) => {
                if new != *tuning {
                    tracing::info!("the settings in force are now: {new}");
                }
                *tuning = new;
                None
            }
            Err(why) => {
                if self.0.lock().unwrap().1.as_ref() != Some(&why) {
                    tracing::warn!("the settings stay as they were: {why}");
                }
                Some(why)
            }
        };
        self.set(*tuning, wrong);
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
    /// Take the figures of the host file as it is now.
    pub(super) fn retune(&mut self) {
        if let Some(file) = &self.opts.file {
            self.shown.follow(file, &mut self.state.tuning);
        }
    }
}

/// The figures of `file`, or what is wrong with it.
fn read(file: &std::path::Path) -> std::result::Result<Tuning, String> {
    let text = std::fs::read_to_string(file)
        .map_err(|error| format!("the host file cannot be read ({})", error.kind()))?;
    match kit::settings::parse_at::<Options>(&text, file, UNIT) {
        Ok(opts) => opts.tuning.valid().map_err(|_| wrong(&text)),
        Err(kit::settings::ConfigError::Parse { source, .. }) => {
            let at = source.span().and_then(|span| text.get(..span.start));
            Err(match at {
                Some(before) => format!(
                    "the host file is not valid TOML at line {}",
                    before.matches('\n').count() + 1
                ),
                None => "the host file is not valid TOML".into(),
            })
        }
        Err(_) => Err(wrong(&text)),
    }
}

/// Which of the bridge's own settings are not valid. The file is every
/// unit's, and an error of the parser quotes it: only names that this file
/// knows are said, and never a value.
fn wrong(text: &str) -> String {
    let table: toml::Table = text.parse().unwrap_or_default();
    let Some(tuning) = table.get(UNIT).and_then(|own| own.get("tuning")) else {
        return "[bridge] is not valid".into();
    };
    let Some(tuning) = tuning.as_table() else {
        return "[bridge.tuning] is not a table".into();
    };
    let known = Tuning::default().rows().map(|(key, _)| key);
    if tuning.keys().any(|key| !known.contains(&key.as_str())) {
        return "[bridge.tuning] has a key that is not known".into();
    }
    let good = |value: &toml::Value| {
        value
            .as_integer()
            .is_some_and(|n| (1..=u32::MAX.into()).contains(&n))
    };
    match known
        .iter()
        .find(|key| tuning.get(**key).is_some_and(|v| !good(v)))
    {
        Some(key) => format!("[bridge.tuning] {key} is not a whole number from 1"),
        None => "[bridge] is not valid".into(),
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

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The file is every unit's. Neither the log nor the health check says
    /// what stands in it, nor where it is (review 12577 item 5).
    #[test]
    fn a_bad_host_file_is_reported_without_its_text_or_path() {
        let sink = Sink::default();
        let writer = sink.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);
        let log = || String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("sentinel")
            .tempdir()
            .unwrap();
        let file = dir.path().join("host.toml");
        let own = "[bridge]\nhost='one'\nroles='roles'\ndata_dir='d'\ncontracts='c'\n";
        let shown = Shown::default();
        let mut tuning = Tuning::default();
        std::fs::write(&file, format!("{own}[bridge.tuning]\nquiet_beats=3\n")).unwrap();
        shown.follow(&file, &mut tuning);
        assert!(shown.check().line().starts_with("ok"), "{}", log());
        for (text, says) in [
            (
                format!("{own}[forge]\ntoken = \"sentinel\n"),
                "TOML at line 7",
            ),
            (format!("{own}sentinel"), "TOML at line 6"),
            (format!("{own}host='sentinel'"), "TOML at line 6"),
            (format!("{own}sentinel='sentinel'"), "[bridge] is not valid"),
            ("bridge='sentinel'".into(), "[bridge] is not valid"),
            (format!("{own}tuning='sentinel'"), "is not a table"),
            (
                format!("{own}[bridge.tuning]\nsentinel=1"),
                "a key that is not known",
            ),
            (
                format!("{own}[bridge.tuning]\nlate_note_s='sentinel'"),
                "late_note_s is not a whole number",
            ),
            (
                format!("{own}[bridge.tuning]\nlate_note_s=0"),
                "late_note_s is not a whole number",
            ),
        ] {
            std::fs::write(&file, text).unwrap();
            let logged = log().lines().count();
            for _ in 0..3 {
                shown.follow(&file, &mut tuning);
                let line = shown.check().line();
                assert!(line.starts_with("warn") && line.contains(says), "{line}");
                assert!(line.contains("quiet_beats 3"), "{line}");
                assert!(!line.contains("sentinel"), "{line}");
            }
            assert_eq!(tuning.quiet_beats, 3);
            assert!(log().lines().count() <= logged + 1, "{}", log());
        }
        std::fs::remove_file(&file).unwrap();
        shown.follow(&file, &mut tuning);
        assert!(shown.check().line().contains("cannot be read"));
        assert!(log().contains("cannot be read") && log().contains("TOML at line 7"));
        assert!(!log().contains("sentinel"), "{}", log());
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
            "quite_beats=3",
        ] {
            assert!(read(&format!("[bridge.tuning]\n{bad}\n")).is_err(), "{bad}");
        }
    }
}
