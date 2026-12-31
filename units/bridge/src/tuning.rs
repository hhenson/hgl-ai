//! The figures of the bridge that a host may set, in `[bridge.tuning]` of its
//! file. They are read again at each beat: a change needs no restart, a value
//! that is not valid leaves the last good ones in force, and the health check
//! `settings` shows those.
use super::*;
use kit::hub::nats::ACK_WAIT;
use tokio::sync::watch;

const BEAT_S: u32 = 30;

pub(super) fn beat() -> chrono::Duration {
    chrono::Duration::seconds(BEAT_S.into())
}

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
    /// What a bound worker does now is stated at once when it changes, and
    /// again after this many beats without a change. Every reader of the event
    /// pays for each.
    pub state_beats: u32,
    /// A late note for a clearing that is not marked yet is looked at again
    /// after this.
    pub late_note_s: u32,
    /// A control seat's call that the hub did not answer is made again after
    /// this. At most a beat, for the lease ends two beats after a missed one.
    pub hub_retry_s: u32,
    /// A control seat that another host serves is taken over, or its document
    /// written, only once that host has not written it for this long. At least
    /// [`activity::GAP`], for which a bridge takes its own seat as held.
    pub seat_lease_s: u32,
    /// Each login is read again after this, or sooner where a guard of the
    /// rules takes only younger figures.
    pub usage_every_s: u32,
    /// But never sooner after a reading than this, also after a turn, except
    /// when a per-login file is replaced (renewed), which wakes a reading at
    /// once at the next beat.
    pub usage_min_s: u32,
    /// How long one command of a seat adaptor may take for a reading.
    pub usage_limit_s: u32,
    /// No model starts under a login that was last read longer ago than this,
    /// or than a guard of the rules takes.
    pub usage_age_s: u32,
    /// Without effect: every waiting note stays whole. It is still taken, so
    /// that a bridge starts with a host file that sets it.
    pub held_notes: serde::de::IgnoredAny,
    /// A note returned at a stop comes again after this, by when the stopping
    /// process no longer pulls it. So does a request that a standby gives back.
    /// At most the hub's wait for an acknowledgement: the next start keeps the
    /// notes' order for that long.
    pub return_after_s: u32,
    /// The load of this machine is read and written this often.
    pub load_every_s: u32,
    /// How far apart the rows of its history are, each the mean of its samples.
    pub load_history_every_s: u32,
    /// How far back the history goes.
    pub load_history_s: u32,
    /// The most rows that it has. The oldest also go where the document would pass 1 MiB.
    pub load_history_rows: u32,
    /// The most volumes that the host file may name.
    pub load_volumes: u32,
    /// The machine is silent once its document is older than so many times
    /// `load_every_s`. The document states it to its readers.
    pub load_silent_after: u32,
    /// How long after one event of this host's free room and trees the next is
    /// made. Each walks every tree.
    pub host_every_s: u32,
    /// How long the hub's monitor port may take to state how full the hub's store
    /// is, and at most `load_every_s`.
    pub hub_store_wait_s: u32,
    /// The most bytes that its answer may have.
    pub hub_store_answer_bytes: u32,
    /// How long the volumes that the host file names may take to state their room,
    /// and at most `load_every_s`.
    pub volume_wait_s: u32,
    /// How long a seat waits for the report of a debugger or a test writer that
    /// it asked for. Then it is told that none came, and goes on.
    pub helper_report_s: u32,
    /// The forge is asked this often whether the seats' Git login reads the repositories
    /// of the context layers and the records, and sooner where these change.
    pub repositories_every_s: u32,
    /// How long it may take to answer for one of them.
    pub repositories_wait_s: u32,
    /// How long `hgl-ai tree` may take for an override of the operator's.
    pub tree_limit_s: u32,
    /// How long `hgl-ai bridge override` waits for the answer. The command reads it
    /// from its own host's file, each time that it runs.
    pub override_wait_s: u32,
    /// How many receipts of ended waits a seat's document keeps, the newest. A
    /// repeat of a request whose receipt is gone is refused.
    pub wait_receipts: u32,
}

const HOUR_S: u32 = 3600;
const LEAST_LEASE_S: u32 = activity::GAP.num_seconds() as u32;
/// The receipts share the seat's document, and its limit, with all else in it.
const MOST_RECEIPTS: u32 = 64;
/// Each look at a volume has a thread of its own.
const MOST_VOLUMES: u32 = 64;
/// As the kit has it for `[kit] silent_after`. At 1 each late sample would count as silence.
const SILENT_AFTER: std::ops::RangeInclusive<u32> = 2..=100;

impl Default for Tuning {
    fn default() -> Self {
        Self {
            close_again_s: 30,
            debt_retry_s: HOUR_S,
            quiet_beats: 10,
            state_beats: 20,
            late_note_s: 30,
            hub_retry_s: 2,
            seat_lease_s: LEAST_LEASE_S,
            usage_every_s: 900,
            usage_min_s: 60,
            usage_limit_s: 300,
            usage_age_s: HOUR_S,
            held_notes: serde::de::IgnoredAny,
            return_after_s: 1,
            load_every_s: 30,
            load_history_every_s: 600,
            load_history_s: 86400,
            load_history_rows: 288,
            load_volumes: 8,
            load_silent_after: kit::Alive::SILENT_AFTER as u32,
            host_every_s: 600,
            hub_store_wait_s: 5,
            hub_store_answer_bytes: 1 << 20,
            volume_wait_s: 5,
            helper_report_s: HOUR_S,
            repositories_every_s: 600,
            repositories_wait_s: 30,
            tree_limit_s: 600,
            override_wait_s: 300,
            wait_receipts: 32,
        }
    }
}

impl Tuning {
    fn rows(&self) -> [(&'static str, u32); 28] {
        [
            ("close_again_s", self.close_again_s),
            ("debt_retry_s", self.debt_retry_s),
            ("quiet_beats", self.quiet_beats),
            ("state_beats", self.state_beats),
            ("late_note_s", self.late_note_s),
            ("hub_retry_s", self.hub_retry_s),
            ("seat_lease_s", self.seat_lease_s),
            ("usage_every_s", self.usage_every_s),
            ("usage_min_s", self.usage_min_s),
            ("usage_limit_s", self.usage_limit_s),
            ("usage_age_s", self.usage_age_s),
            ("return_after_s", self.return_after_s),
            ("load_every_s", self.load_every_s),
            ("load_history_every_s", self.load_history_every_s),
            ("load_history_s", self.load_history_s),
            ("load_history_rows", self.load_history_rows),
            ("load_volumes", self.load_volumes),
            ("load_silent_after", self.load_silent_after),
            ("host_every_s", self.host_every_s),
            ("hub_store_wait_s", self.hub_store_wait_s),
            ("hub_store_answer_bytes", self.hub_store_answer_bytes),
            ("volume_wait_s", self.volume_wait_s),
            ("helper_report_s", self.helper_report_s),
            ("repositories_every_s", self.repositories_every_s),
            ("repositories_wait_s", self.repositories_wait_s),
            ("tree_limit_s", self.tree_limit_s),
            ("override_wait_s", self.override_wait_s),
            ("wait_receipts", self.wait_receipts),
        ]
    }

    pub(super) fn valid(self) -> kit::settings::Result<Self> {
        let zero = self.rows().into_iter().find(|(_, value)| *value == 0);
        let wrong = if let Some((key, _)) = zero {
            format!("{key} is 0")
        } else if self.hub_retry_s > BEAT_S {
            format!("hub_retry_s is over {BEAT_S}, the beat")
        } else if self.seat_lease_s < LEAST_LEASE_S {
            format!("seat_lease_s is under {LEAST_LEASE_S}, so a seat could have two bridges")
        } else if self.return_after() > ACK_WAIT {
            // The next start keeps the order of what came before it for no longer.
            format!(
                "return_after_s is over {}, the hub's wait for an acknowledgement",
                ACK_WAIT.as_secs()
            )
        } else if self.load_every_s > self.load_history_every_s {
            "load_every_s is over load_history_every_s, so a row would have no sample".into()
        } else if self.load_history_s.div_ceil(self.load_history_every_s) > self.load_history_rows {
            format!(
                "load_history_s is over {} times load_history_every_s, the most rows by \
                 load_history_rows",
                self.load_history_rows
            )
        } else if self.load_volumes > MOST_VOLUMES {
            format!("load_volumes is over {MOST_VOLUMES}")
        } else if !SILENT_AFTER.contains(&self.load_silent_after) {
            format!(
                "load_silent_after is not from {} to {}",
                SILENT_AFTER.start(),
                SILENT_AFTER.end()
            )
        } else if self.wait_receipts > MOST_RECEIPTS {
            format!("wait_receipts is over {MOST_RECEIPTS}")
        } else {
            return Ok(self);
        };
        Err(kit::settings::ConfigError::Invalid(format!(
            "[bridge.tuning] {wrong}"
        )))
    }

    /// The figures of the host file for a command, which most hosts run with no
    /// `[bridge]`. A bad table gives the defaults, and why: a way out has to go on.
    pub(super) fn for_command(file: Result<PathBuf>) -> InForce {
        #[derive(Default, Deserialize)]
        #[serde(default)]
        struct Table {
            tuning: Tuning,
        }
        let Some(file) = file.ok().filter(|file| file.exists()) else {
            return Default::default();
        };
        let read = kit::settings::load_from::<Table>(&file, "bridge");
        match read.and_then(|table| table.tuning.valid()) {
            Ok(tuning) => (tuning, None),
            Err(error) => (Self::default(), Some(error.to_string())),
        }
    }

    pub(super) fn override_wait(&self) -> chrono::Duration {
        chrono::Duration::seconds(self.override_wait_s.into())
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

    pub(super) fn seat_lease(&self) -> chrono::Duration {
        chrono::Duration::seconds(self.seat_lease_s.into())
    }

    pub(super) fn host_every(&self) -> chrono::Duration {
        chrono::Duration::seconds(self.host_every_s.into())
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
mod tests {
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

    #[tokio::test(start_paused = true)]
    async fn a_retune_error_shows_no_text_of_the_host_file() {
        use kit::testing::player::{PLAYED_HOST, Player};
        const MARKER: &str = "marker-0b1e";
        // For the whole process: a scoped one can miss the lines of a call that
        // another test's thread made first. No other test here sets one.
        let subscriber = tracing_subscriber::fmt()
            .with_writer(|| ThreadLog)
            .with_ansi(false)
            .finish();
        tracing::subscriber::set_global_default(subscriber).unwrap();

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
        let read = || Tuning::for_command(Ok(file.clone()));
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
        let most = "load_every_s=1\nload_history_every_s=60\nload_history_s=17280";
        let set = read(&format!("[bridge.tuning]\n{most}\n")).unwrap();
        assert_eq!(set.load_history_s, 288 * 60);
        let more = "load_history_s=600000\nload_history_rows=1000\nload_volumes=64";
        let set = read(&format!("[bridge.tuning]\n{more}\n")).unwrap();
        assert_eq!((set.load_history_rows, set.load_volumes), (1000, 64));
        for beats in [2, 100] {
            let set = read(&format!("[bridge.tuning]\nload_silent_after={beats}\n")).unwrap();
            assert_eq!(set.load_silent_after, beats);
        }
        let set = read("[bridge.tuning]\nreturn_after_s=300\n").unwrap();
        assert_eq!(set.return_after_s, 300);
        let set = read("[bridge.tuning]\nwait_receipts=64\n").unwrap();
        assert_eq!(set.wait_receipts, 64);
        assert_eq!(set.seat_lease_s, 120);
        let set = read("[bridge.tuning]\nseat_lease_s=121\n").unwrap();
        assert_eq!(set.seat_lease(), chrono::Duration::seconds(121));
        // An older host file can set this one, which has no effect any more.
        let set = read("[bridge.tuning]\nheld_notes=1\n").unwrap();
        assert_eq!(set, Tuning::default());
        for bad in [
            "quiet_beats=0",
            "quiet_beats=-1",
            "quiet_beats='x'",
            "hub_retry_s=0",
            "hub_retry_s=31",
            "seat_lease_s=0",
            "seat_lease_s=119",
            "return_after_s=0",
            "return_after_s=301",
            "quite_beats=3",
            "load_every_s=0",
            "load_every_s=601",
            "load_history_every_s=299",
            "load_history_s=172801",
            "load_history_rows=0",
            "load_history_rows=143",
            "load_volumes=0",
            "load_volumes=65",
            "load_silent_after=0",
            "load_silent_after=1",
            "load_silent_after=101",
            "host_every_s=0",
            "hub_store_wait_s=0",
            "hub_store_answer_bytes=0",
            "volume_wait_s=0",
            "helper_report_s=0",
            "tree_limit_s=0",
            "override_wait_s=0",
            "wait_receipts=0",
            "wait_receipts=65",
        ] {
            assert!(read(&format!("[bridge.tuning]\n{bad}\n")).is_err(), "{bad}");
        }
    }
}
