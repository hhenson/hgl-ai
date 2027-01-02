//! The figures of the bridge that a host may set, in `[bridge.tuning]` of its
//! file. The type, the defaults and the rules are the kit's (`kit::tuning`).
//! Live rules overlay those settings. A bad update keeps the last usable
//! figures in force and the `settings` health check reports the reason.
use super::*;
use kit::tuning::{BEAT_S, LEAST_LEASE_S};
use tokio::sync::watch;

// The kit cannot see for how long this bridge takes its own seat as held.
const _: () = assert!(LEAST_LEASE_S as i64 >= activity::GAP.num_seconds());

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
#[derive(Clone, Copy, Deserialize)]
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

/// Of `[bridge]` the host alone, for a command.
#[derive(Deserialize)]
struct Named {
    host: Option<String>,
}

/// The host that `[bridge]` names. What else is in the table, or is missing or wrong there,
/// does not matter to a command.
pub(super) fn local_host(file: Result<PathBuf>) -> Option<String> {
    let named = kit::settings::load_from::<Named>(&file.ok()?, "bridge");
    named.ok()?.host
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
        let mut tuning = table.remove("tuning");
        if let Some(legacy) = table.remove("seat_alive_s")
            && let Some(figures) = tuning
                .get_or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut()
        {
            figures.entry("seat_alive_s").or_insert(legacy);
        }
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

/// Read a numeric override that has already passed the rules schema.
pub(super) fn number(value: &Value, key: &str, max: u32) -> Result<Option<u32>> {
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_u64()
        .filter(|n| (1..=u64::from(max)).contains(n))
        .map(|n| Some(n as u32))
        .with_context(|| format!("invalid rules setting {key}"))
}

fn figures(local: Tuning, rules: &Value, host: &str) -> Result<Tuning> {
    Ok(local.with_overrides(|key| {
        rules["bridge"][key][host]
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
    })?)
}

/// The figures of a command, with the live wait of its `host`. A way out has to go on, so
/// rules that cannot be read leave the file's wait.
pub(super) async fn with_live_wait(hub: &dyn Hub, host: Option<&str>, file: InForce) -> InForce {
    let Some(host) = host else { return file };
    let live = async {
        let rules = hub.doc_get(RULES).await?;
        let rules = rules.map_or(Value::Null, |doc| doc.value);
        let key = "override_wait_s";
        number(&rules["bridge"][key][host], key, u32::MAX)
    };
    match live.await {
        Ok(Some(override_wait_s)) => {
            let tuning = Tuning {
                override_wait_s,
                ..file.0
            };
            (tuning, None)
        }
        Ok(None) => file,
        Err(error) => {
            tracing::warn!("the wait of the live rules is not used: {error:#}");
            file
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Limits {
    pub note_readers_per_minute: usize,
    pub repositories_at_once: usize,
    pub max_in_flight: usize,
    pub ready_attempts: usize,
    pub store_warn_percent: Option<u32>,
    pub store_fail_percent: Option<u32>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            note_readers_per_minute: Sweep::default().per_minute.get(),
            repositories_at_once: repositories::AT_ONCE,
            max_in_flight: note_send::MAX_IN_FLIGHT,
            ready_attempts: note_send::READY_ATTEMPTS,
            store_warn_percent: None,
            store_fail_percent: None,
        }
    }
}

impl Limits {
    fn from_rules(rules: &Value, host: &str, sweep: Sweep) -> Result<Self> {
        let bridge = &rules["bridge"];
        let count = |key: &str, default: usize, max| -> Result<usize> {
            Ok(number(&bridge[key][host], key, max)?.map_or(default, |n| n as usize))
        };
        let defaults = Self::default();
        let store = &rules["install"]["client"][host];
        Ok(Self {
            note_readers_per_minute: count(
                "note_readers_per_minute",
                sweep.per_minute.get(),
                u32::MAX,
            )?,
            repositories_at_once: count(
                "repositories_at_once",
                defaults.repositories_at_once,
                1024,
            )?,
            max_in_flight: count("max_in_flight", defaults.max_in_flight, 1024)?,
            ready_attempts: count("ready_attempts", defaults.ready_attempts, 1024)?,
            store_warn_percent: number(&store["store_warn_percent"], "store_warn_percent", 99)?,
            store_fail_percent: number(&store["store_fail_percent"], "store_fail_percent", 100)?,
        })
    }
}

pub(super) fn model_pins(
    opts: &Options,
    rules: &Value,
    previous: &BTreeMap<String, BTreeMap<String, String>>,
) -> (BTreeMap<String, BTreeMap<String, String>>, Option<String>) {
    let mut pins = opts.models.clone();
    let mut warning = None;
    if let Some(families) = rules["bridge"]["models"][&opts.host].as_object() {
        for (family, tiers) in families {
            for (tier, model) in tiers.as_object().into_iter().flatten() {
                let Some(pin) = pins.get_mut(family).and_then(|tiers| tiers.get_mut(tier)) else {
                    warning = Some("bridge model override requires a configured family and tier");
                    continue;
                };
                let allowed = |model: &str| {
                    rules["models"][model]["family"].as_str() == Some(family.as_str())
                };
                if let Some(model) = model.as_str().filter(|model| allowed(model)) {
                    *pin = model.into();
                } else {
                    warning = Some(
                        "bridge model override requires a catalogued model of the configured family",
                    );
                    if let Some(model) = previous.get(family).and_then(|tiers| tiers.get(tier))
                        && allowed(model)
                    {
                        *pin = model.clone();
                    }
                }
            }
        }
    }
    (pins, warning.map(|why| format!("bridge rules: {why}")))
}

/// The figures in force, and why the file's are not.
pub(super) type InForce = (Tuning, Option<String>);

/// What the health check shows. A task that goes by the figures follows it.
#[derive(Clone, Default)]
pub(super) struct Shown(Arc<watch::Sender<Effective>>);

#[derive(Clone, Default, PartialEq)]
pub(super) struct Effective(pub Tuning, Option<String>, pub Limits);

impl Shown {
    pub fn set(&self, tuning: Tuning, wrong: Option<String>) {
        self.update(Effective(tuning, wrong, Limits::default()));
    }

    fn update(&self, next: Effective) {
        self.0.send_if_modified(|current| {
            if *current == next {
                return false;
            }
            *current = next;
            true
        });
    }

    pub fn limits(&self) -> Limits {
        self.0.borrow().2
    }

    #[cfg(test)]
    pub fn set_sweep_for_test(&self, limit: usize) {
        self.0
            .send_modify(|settings| settings.2.note_readers_per_minute = limit);
    }

    pub fn tuning(&self) -> Tuning {
        self.0.borrow().0
    }

    /// It ends when the last `Shown` goes.
    pub fn follow(&self) -> watch::Receiver<Effective> {
        self.0.subscribe()
    }

    pub fn check(&self) -> kit::Check {
        let Effective(tuning, wrong, limits) = &*self.0.borrow();
        let tuning = format!(
            "{tuning}, note_readers_per_minute {}, repositories_at_once {}, max_in_flight {}, ready_attempts {}",
            limits.note_readers_per_minute,
            limits.repositories_at_once,
            limits.max_in_flight,
            limits.ready_attempts
        );
        match wrong {
            None => kit::Check::ok("settings", tuning),
            Some(why) => kit::Check::warn(
                "settings",
                format!("{tuning}, as last read: {why}"),
                "check the bridge host file and live rules",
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
        let local = self.state.local_tuning.get_or_insert(self.opts.tuning);
        if let Some(file) = &self.opts.file {
            match Options::load_host(file) {
                Ok(opts) => {
                    *local = opts.tuning;
                    self.accounts.set_base_logins(opts.logins);
                }
                Err(error) => {
                    tracing::warn!("the settings stay as they were: {error}");
                    issues.push(error.to_string());
                }
            }
        }
        if let Some(file) = &self.opts.file {
            match kit::settings::load_from::<Sweep>(file, "bridge_note_readers") {
                Ok(sweep) => self.state.sweep = sweep,
                Err(error) => issues.push(error.to_string()),
            }
        }
        let local = *local;
        let renewal_pace = local.usage_every_s.max(local.usage_min_s);
        self.accounts.set_renewal_pace(renewal_pace);
        if let Some(file) = &self.opts.file
            && let Ok(count) = load::configured_volume_count(file)
        {
            self.state.configured_volumes = count;
        }
        let rules = &self.state.rules;
        let host = &self.opts.host;
        let effective = figures(local, rules, host)
            .and_then(|tuning| Ok((tuning, Limits::from_rules(rules, host, self.state.sweep)?)));
        match effective {
            Ok((mut tuning, limits)) => {
                if tuning.load_volumes != local.load_volumes
                    && tuning.load_volumes < self.state.configured_volumes
                {
                    issues.push(
                        "bridge rules: load_volumes is below the configured volume count".into(),
                    );
                    tuning.load_volumes = self.state.tuning.load_volumes;
                }
                if tuning != self.state.tuning {
                    tracing::info!("the settings in force are now: {tuning}");
                }
                self.state.tuning = tuning;
                self.opts.tuning = tuning;
                self.state.limits = limits;
            }
            Err(error) => issues.push(format!("bridge rules: {error}")),
        }
        if let Some(error) = &self.state.rules_error {
            issues.push(error.clone());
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
        let tuning = &self.state.tuning;
        if tuning.usage_every_s.max(tuning.usage_min_s) > renewal_pace
            && self.opts.logins.values().any(accounts::renews_by_file)
        {
            issues.push(format!(
                "bridge rules: the usage interval is over the host file's, by which seat-claude \
                 renews: claude logins are read at least every {renewal_pace} s"
            ));
        }
        if !loaded.errors.is_empty() {
            let joined = loaded.errors.join("; ");
            tracing::warn!("login files: {joined}");
            issues.push(joined);
        }
        self.shown.update(Effective(
            self.state.tuning,
            logins::format_errors(&issues),
            self.state.limits,
        ));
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
            unrouted_mends: VecDeque::new(),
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

        // Each revision goes through the same validation and reload as the watch.
        let volumes = "[load]\nvolumes=[{name='a',path='/'},{name='b',path='/'}]";
        write("quiet_beats=3", volumes);
        for (revision, rules, beats, per_minute, volume_limit, health) in [
            (
                1,
                json!({"bridge": {
                    "quiet_beats": {PLAYED_HOST: 7},
                    "note_readers_per_minute": {PLAYED_HOST: 2},
                    "load_volumes": {PLAYED_HOST: 4},
                    "note_reader_idle_s": {PLAYED_HOST: 2419200}
                }}),
                7,
                2,
                4,
                "ok",
            ),
            (
                2,
                json!({"bridge": {
                    "quiet_beats": {PLAYED_HOST: 8},
                    "load_every_s": {PLAYED_HOST: 601}
                }}),
                7,
                2,
                4,
                "warn",
            ),
            (
                3,
                json!({"bridge": {
                    "quiet_beats": {PLAYED_HOST: 9},
                    "load_volumes": {PLAYED_HOST: 1}
                }}),
                9,
                50,
                4,
                "warn",
            ),
            (4, json!({}), 3, 50, 8, "ok"),
        ] {
            if revision == 3 {
                write("quiet_beats=3", "[load]\nvolumes='bad'");
            }
            bridge
                .reload(Doc {
                    name: RULES.into(),
                    value: rules,
                    revision: Revision(revision),
                    created: bridge.bus.hub.clock().now(),
                })
                .await
                .unwrap();
            assert_eq!(bridge.state.tuning.quiet_beats, beats);
            assert_eq!(bridge.opts.tuning.quiet_beats, beats);
            assert_eq!(bridge.shown.limits().note_readers_per_minute, per_minute);
            assert_eq!(bridge.state.tuning.load_volumes, volume_limit);
            let idle = match revision {
                1 | 2 => 2419200,
                _ => Tuning::default().note_reader_idle_s,
            };
            assert_eq!(bridge.opts.tuning.note_reader_idle_s, idle);
            let line = bridge.shown.check().line();
            assert!(line.starts_with(health), "{line}");
        }
    }

    #[test]
    fn model_overrides_use_configured_tiers_and_catalogued_families() {
        let opts: Options = serde_json::from_value(json!({
            "host": "one", "roles": "roles", "data_dir": "d",
            "models": {"gpt": {"standard": "local", "small": "local-small"}}
        }))
        .unwrap();
        let mut rules = json!({
            "bridge": {"models": {"one": {"gpt": {"standard": "new", "small": "new-small"}}}},
            "models": {"new": {"family": "gpt"}, "new-small": {"family": "gpt"}}
        });
        let (previous, warning) = model_pins(&opts, &rules, &BTreeMap::new());
        assert!(warning.is_none());
        assert_eq!(previous["gpt"]["standard"], "new");
        assert_eq!(previous["gpt"]["small"], "new-small");

        rules["bridge"]["models"]["one"]["gpt"] = json!({"small": "unknown"});
        let (pins, warning) = model_pins(&opts, &rules, &previous);
        assert!(warning.is_some());
        assert_eq!(pins["gpt"]["standard"], "local");
        assert_eq!(pins["gpt"]["small"], "new-small");

        rules["models"]["new-small"]["family"] = json!("claude");
        let (pins, warning) = model_pins(&opts, &rules, &pins);
        assert!(warning.is_some());
        assert_eq!(pins["gpt"]["small"], "local-small");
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

    #[tokio::test(start_paused = true)]
    async fn a_command_waits_as_the_live_rules_of_its_host_say() {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let hub = p.connect("operator");
        let file = (
            Tuning {
                override_wait_s: 40,
                ..Default::default()
            },
            Some("it is bad".to_owned()),
        );
        let wait = async |host| with_live_wait(&*hub, host, file.clone()).await;
        assert_eq!(wait(Some("one")).await, file);
        let rules = json!({"bridge": {"override_wait_s": {"one": 20, "bad": 0}}});
        p.connect("rules").doc_create(RULES, rules).await.unwrap();
        let (tuning, wrong) = wait(Some("one")).await;
        assert_eq!((tuning.override_wait_s, wrong), (20, None));
        for other in [Some("two"), Some("bad"), None] {
            assert_eq!(wait(other).await, file, "{other:?}");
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
        assert_eq!(read("seat_alive_s=60\n").unwrap().seat_alive_s, 60);
        let set = read("seat_alive_s=60\n[bridge.tuning]\nseat_alive_s=47\n").unwrap();
        assert_eq!(set.seat_alive_s, 47);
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
            ("seat_alive_s=0", "seat_alive_s"),
        ] {
            let error = read(&format!("[bridge.tuning]\n{bad}\n")).unwrap_err();
            let said = error.to_string();
            assert!(said.contains("[bridge.tuning]"), "{bad}: {said}");
            assert!(said.contains(key), "{bad}: {said}");
        }
        assert!(read("tuning=3\n").is_err());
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
