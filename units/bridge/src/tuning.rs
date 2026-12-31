//! The figures of the bridge that a host may set, in `[bridge.tuning]` of its
//! file. The type, the defaults and the rules are the kit's (`kit::tuning`).
//! They are read again at each beat: a change needs no restart, a value that is
//! not valid leaves the last good ones in force, and the health check
//! `settings` shows those.
use super::*;
use kit::tuning::{BEAT_S, LEAST_LEASE_S};
use tokio::sync::watch;

// The kit cannot see for how long this bridge takes its own seat as held.
const _: () = assert!(LEAST_LEASE_S as i64 >= activity::GAP.num_seconds());

/// The default of `[bridge]` `seat_alive_s`. That key is the bridge's own, as nothing else
/// reads it, and stands beside the kit's figures.
const SEAT_ALIVE_S: u32 = 600;

impl RunState {
    pub(super) fn seat_alive(&self) -> chrono::Duration {
        let set = self.seat_alive_s.map_or(SEAT_ALIVE_S, |s| s.get());
        chrono::Duration::seconds(set.into())
    }
}

pub(super) fn beat() -> chrono::Duration {
    chrono::Duration::seconds(BEAT_S.into())
}

/// In both serving and shutdown, offer ready events one poll after a
/// beat overran. The next selection gives renewal priority again.
pub(super) async fn wait_beat(clock: &dyn kit::Clock, at: Time, after_beat: bool) {
    if after_beat && clock.now() >= at {
        tokio::task::yield_now().await;
    }
    clock.until(at).await;
}

/// How many readers one minute of the background sweep may inspect.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Sweep {
    pub per_minute: std::num::NonZeroUsize,
}

impl Default for Sweep {
    fn default() -> Self {
        Self {
            per_minute: std::num::NonZeroUsize::new(50).unwrap(),
        }
    }
}

/// Of `[bridge]` the figures alone, for the kit's reader.
#[derive(Deserialize)]
pub(super) struct Table {
    tuning: Option<toml::Value>,
}

impl Table {
    pub fn read(self) -> kit::settings::Result<Tuning> {
        Tuning::from_table(self.tuning.as_ref())
    }
}

/// The whole of `[bridge]`, of one parse, with its figures apart for the kit's reader.
#[derive(Deserialize)]
#[serde(try_from = "toml::Table")]
pub(super) struct HostTable {
    opts: Options,
    figures: Table,
}

impl TryFrom<toml::Table> for HostTable {
    type Error = toml::de::Error;

    fn try_from(mut table: toml::Table) -> Result<Self, Self::Error> {
        let tuning = table.remove("tuning");
        Ok(Self {
            opts: table.try_into()?,
            figures: Table { tuning },
        })
    }
}

impl HostTable {
    pub fn read(self) -> kit::settings::Result<Options> {
        Ok(Options {
            tuning: self.figures.read()?,
            ..self.opts
        })
    }
}

/// The figures of the host file for a command, which most hosts run with no
/// `[bridge]`. A bad table gives the defaults, and why: a way out has to go on.
pub(super) fn for_command(file: Result<PathBuf>) -> InForce {
    let Some(file) = file.ok().filter(|file| file.exists()) else {
        return Default::default();
    };
    match kit::settings::load_from::<Table>(&file, "bridge").and_then(Table::read) {
        Ok(tuning) => (tuning, None),
        Err(error) => (Tuning::default(), Some(error.to_string())),
    }
}

/// The figures in force, and why the file's are not.
pub(super) type InForce = (Tuning, Option<String>);

/// What the health check shows. A task that goes by the figures follows it.
#[derive(Clone, Default)]
pub(super) struct Shown(Arc<watch::Sender<InForce>>);

impl Shown {
    pub fn set(&self, tuning: Tuning, wrong: Option<String>) {
        self.0.send_replace((tuning, wrong));
    }

    pub fn tuning(&self) -> Tuning {
        self.0.borrow().0
    }

    /// It ends when the last `Shown` goes.
    pub fn follow(&self) -> watch::Receiver<InForce> {
        self.0.subscribe()
    }

    pub fn check(&self) -> kit::Check {
        let (tuning, wrong) = &*self.0.borrow();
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
    pub(super) fn refresh_logins(&mut self) {
        self.retune();
        self.accounts
            .set(&self.bus, &self.opts, &self.state.tuning, &self.state.rules);
    }

    /// Take the figures and the logins of the host file and `<data_dir>/logins`
    /// as they are now.
    pub(super) fn retune(&mut self) {
        let mut issues = Vec::new();
        if let Some(file) = &self.opts.file {
            match Options::load_host(file) {
                Ok(opts) => {
                    if opts.tuning != self.state.tuning {
                        tracing::info!("the settings in force are now: {}", opts.tuning);
                    }
                    self.state.tuning = opts.tuning;
                    self.opts.tuning = opts.tuning;
                    if opts.seat_alive_s != self.state.seat_alive_s {
                        self.state.seat_alive_s = opts.seat_alive_s;
                        self.opts.seat_alive_s = opts.seat_alive_s;
                        let every = self.state.seat_alive().num_seconds();
                        tracing::info!("seat_alive_s in force is now {every}");
                    }
                    self.accounts.set_base_logins(opts.logins);
                }
                Err(error) => {
                    tracing::warn!("the settings stay as they were: {error}");
                    issues.push(error.to_string());
                }
            }
        }
        let loaded = logins::load(&self.opts.data_dir);
        let (merged, stamps) = loaded.apply(
            self.accounts.base_logins(),
            &self.opts.logins,
            self.accounts.stamps(),
            &self.opts.logins,
        );
        self.opts.logins = merged;
        self.accounts.set_stamps(stamps);
        self.accounts.refresh_programs(&self.opts);
        if !loaded.errors.is_empty() {
            let joined = loaded.errors.join("; ");
            tracing::warn!("login files: {joined}");
            issues.push(joined);
        }
        self.shown
            .set(self.state.tuning, logins::format_errors(&issues));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    thread_local! {
        static LOG: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// Writes to its thread's [`LOG`]: a test here runs on one thread.
    struct ThreadLog;

    impl std::io::Write for ThreadLog {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            LOG.with(|log| log.borrow_mut().extend_from_slice(bytes));
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    pub(crate) fn capture() {
        static START: std::sync::Once = std::sync::Once::new();
        START.call_once(|| {
            let subscriber = tracing_subscriber::fmt()
                .with_writer(|| ThreadLog)
                .with_ansi(false)
                .finish();
            tracing::subscriber::set_global_default(subscriber).unwrap();
        });
        LOG.with(|log| log.borrow_mut().clear());
    }
    pub(crate) fn captured() -> String {
        LOG.with(|log| String::from_utf8(log.borrow().clone()).unwrap())
    }

    #[tokio::test(start_paused = true)]
    async fn a_retune_error_shows_no_text_of_the_host_file() {
        use kit::testing::player::{PLAYED_HOST, Player};
        const MARKER: &str = "marker-0b1e";
        capture();

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let write = |tuning: &str, rest: &str| {
            let text = format!(
                "[bridge]\nhost='{PLAYED_HOST}'\nroles='roles'\ndata_dir='d'\n\
                 [bridge.tuning]\n{tuning}\n{rest}\n"
            );
            std::fs::write(&file, text).unwrap();
        };
        write("quiet_beats=3", "");
        let opts = Options::load_from(&file).unwrap();
        let p = Player::new(&["../../contracts".into()]).unwrap();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let mut bridge = Bridge {
            shown: Default::default(),
            waiting: Default::default(),
            accounts: Default::default(),
            claims: Default::default(),
            drain: service::Drain::load(
                &bus,
                PLAYED_HOST,
                &service::Boot::new(bus.hub.clock().now(), None),
            )
            .await
            .unwrap(),
            opts,
            boot: service::Boot::new(bus.hub.clock().now(), None),
            seats: BTreeMap::new(),
            state: Default::default(),
            bound: BTreeMap::new(),
            astray: Default::default(),
            binds: Vec::new(),
            chores: Default::default(),
            turns: Turns::new(),
            bus,
        };
        bridge.retune();
        let line = bridge.shown.check().line();
        assert!(line.starts_with("ok"), "{line}");

        for (tuning, rest) in [
            // Not TOML, in the bridge's own table and in another unit's.
            (format!("quiet_beats={MARKER}"), String::new()),
            (format!("quiet_beats='{MARKER}"), String::new()),
            (
                "quiet_beats=5".into(),
                format!("[other]\ntoken='{MARKER}' {MARKER}"),
            ),
            // TOML, with a value that the bridge does not take.
            (format!("quiet_beats='{MARKER}'"), String::new()),
        ] {
            write(&tuning, &rest);
            LOG.with(|log| log.borrow_mut().clear());
            bridge.retune();
            let log = LOG.with(|log| String::from_utf8(log.borrow().clone()).unwrap());
            assert!(log.contains("the settings stay as they were"), "{log}");
            assert!(!log.contains(MARKER), "{log}");
            let check = bridge.shown.check();
            let line = check.line();
            assert!(line.starts_with("warn"), "{line}");
            assert!(line.contains("quiet_beats 3,"), "{line}");
            assert!(!format!("{check:?}").contains(MARKER), "{line}");
            assert_eq!(bridge.state.tuning.quiet_beats, 3);
            assert_eq!(bridge.opts.tuning, bridge.state.tuning);
        }
    }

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
    fn a_command_goes_by_the_file_as_it_is_and_by_the_defaults_where_that_is_bad() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let read = || for_command(Ok(file.clone()));
        assert_eq!(read(), (Tuning::default(), None));
        for (text, wait) in [
            ("[hub]\nurl='x'\n", 300),
            ("[bridge.tuning]\noverride_wait_s=20\n", 20),
        ] {
            std::fs::write(&file, text).unwrap();
            let (tuning, wrong) = read();
            assert_eq!(
                (tuning.override_wait(), wrong),
                (chrono::Duration::seconds(wait), None)
            );
        }
        for bad in ["override_wait_s=0", "override_wait_s='x'"] {
            std::fs::write(&file, format!("[bridge.tuning]\n{bad}\n")).unwrap();
            let (tuning, wrong) = read();
            assert_eq!(tuning, Tuning::default());
            assert!(wrong.unwrap().contains("bridge"), "{bad}");
        }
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
        // An older host file can set this one, which has no effect any more.
        let set = read("[bridge.tuning]\nheld_notes=1\n").unwrap();
        assert_eq!(set, Tuning::default());
        // The kit's own tests go through each rule and bound.
        for (bad, key) in [
            ("quiet_beats=0", "quiet_beats"),
            ("quiet_beats='x'", "quiet_beats"),
            ("quite_beats=3", "quite_beats"),
            ("hub_retry_s=31", "hub_retry_s"),
            ("seat_lease_s=119", "seat_lease_s"),
        ] {
            let error = read(&format!("[bridge.tuning]\n{bad}\n")).unwrap_err();
            let said = error.to_string();
            assert!(said.contains("[bridge.tuning]"), "{bad}: {said}");
            assert!(said.contains(key), "{bad}: {said}");
        }
        assert!(read("tuning=3\n").is_err());
        assert!(read("seat_alive_s=60\n").is_ok());
        for bad in ["seat_alive_s=0\n", "seat_alive_s='x'\n"] {
            let said = read(bad).unwrap_err().to_string();
            assert!(said.contains("seat_alive_s"), "{bad}: {said}");
        }
        // A fault elsewhere in `[bridge]` keeps its key and where that is.
        for (bad, why) in [
            ("quite=3", "unknown key `quite`"),
            (
                "[bridge.logins.main]\nruntime=3",
                "a value of the wrong type, in `logins.main.runtime`",
            ),
        ] {
            let said = read(&format!("{bad}\n")).unwrap_err().to_string();
            assert!(said.ends_with(why), "{bad}: {said}");
        }
    }

    #[test]
    fn options_read_by_serde_alone_have_their_figures() {
        let read = |tuning: Value| {
            serde_json::from_value::<Options>(json!({
                "host": "one", "roles": "roles", "data_dir": "d", "tuning": tuning
            }))
            .map(|opts| opts.tuning.quiet_beats)
        };
        assert_eq!(read(json!({"quiet_beats": 3})).unwrap(), 3);
        for bad in [json!({"quiet_beats": "x"}), json!({"quite_beats": 3})] {
            assert!(read(bad).is_err());
        }
    }
}
