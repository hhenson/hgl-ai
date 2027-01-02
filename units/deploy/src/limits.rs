//! Effective deployment limits from the host file and the shared rules record.
//! The set and host reports retain the last usable figures.
use super::*;
use hgl_ai_kit::hub::nats::MAX_DOC_BYTES;
use hgl_ai_kit::settings::{ConfigError, load_from};
use serde::de::IgnoredAny;
use std::path::Path;
use tokio::sync::watch;

// The longest entry of each kind: an ID has at most 160 characters.
const REQUEST_BYTES: f64 = 192.0;
const SIGNED_BYTES: f64 = 164.0;
const ROLL_BYTES: f64 = 1024.0;

/// `missing_round_seconds` is at least so much above the longest single wait of an
/// agent and `fetch_save_seconds` together.
const MISSING_MARGIN: Duration = Duration::from_secs(120);
const MISSING_MOST: Duration = Duration::from_secs(86_400);

/// `[deploy]` of the host file. `T` requires `host`, which is in every host
/// file: one cut short then does not count as one that asks for the defaults.
/// The fleet sees the refusal, so it leaves out the path, raw text and values
/// of the file.
pub(crate) fn load_table<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    load_from(path, "deploy").map_err(|e| match e {
        ConfigError::Read { source, .. } => anyhow::anyhow!("cannot read: {}", source.kind()),
        ConfigError::Parse { at, .. } => match at {
            Some((line, col)) => anyhow::anyhow!("cannot parse at line {line}, column {col}"),
            None => anyhow::anyhow!("cannot parse"),
        },
        ConfigError::Table { fault, .. } => anyhow::anyhow!("cannot parse: {fault}"),
        _ => anyhow::anyhow!("[deploy] is not a table"),
    })
}

/// Shares are of the largest document that the hub takes.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
#[serde(default)]
pub struct Limits {
    /// Health warns about a document above this share.
    pub warn: f64,
    /// Prune the set before the next tick above this share.
    pub pressure: f64,
    /// Retire finished orders from a host report above this share, down to
    /// `rest`. Health warns only if that did not make enough room.
    pub retire: f64,
    pub rest: f64,
    /// Attempts kept beyond those in use: builds at each version and
    /// platform, passing ones apart, displaced runs of each build, and builds
    /// of each unit with no known landing. So many landings of a unit stay
    /// known.
    pub attempts: usize,
    /// The last landings of each unit, and the last ones before each release
    /// in use, that keep all their results.
    pub landings: usize,
    /// The last dropped landings of each unit whose places stay apart. A place
    /// between older ones, if it becomes known late, is in doubt.
    pub dropped: usize,
    /// Rolls that can wait, and the places more that an override has.
    pub asks: usize,
    pub overrides: usize,
    /// Unsigned requests remembered by ID. An older request is refused.
    pub requests: usize,
    /// Signed orders from elsewhere. Their IDs have no order, so none is dropped.
    pub signed: usize,
    /// Finished restarts kept for each host.
    pub restarts: usize,
    /// Orders in a row that end interrupted, before or in their install, and then
    /// end their request. An override holds up the ordinary rolls meanwhile.
    pub interruptions: usize,
    /// Between two questions to a process that has started, until the one to
    /// verify answers.
    pub health_every_seconds: u64,
    /// From the hand-over to a healthy answer, and from the start of a roll-back
    /// to a restored service.
    pub health_seconds: u64,
    /// The least time to ask a version already put back, for an agent that
    /// was away. A roll never gets more than its deadline.
    pub health_restored_seconds: u64,
    /// How long a healthy process may stand by until the old one hands over to it. The roll
    /// is then taken back. Keep it above the unit's own limit for a handoff.
    ///
    /// setting: 10800 | file | move: service policy #7618
    pub takeover_seconds: u64,
    /// The least time for an agent to see its new program and end: a few of its
    /// looks. A roll waits this long, or `health_seconds` if that is more.
    pub own_end_seconds: u64,
    /// How old the last look at the set may be when the incoming slot starts. An agent
    /// that was suspended meanwhile looks again, and no build is marked failed.
    pub authorisation_seconds: u64,
    /// A host whose report did not change for so long after a round is gone:
    /// health has `missing-round`, it gets no order and its flight can be ended.
    pub missing_round_seconds: u64,
    /// An agent that fetches an artifact saves its report each time that this
    /// has passed.
    pub fetch_save_seconds: u64,
    /// How often an agent asks for one piece of an artifact, each time for `ask_seconds`,
    /// before the order is cancelled.
    pub fetch_tries: usize,
    /// One call of the helper, such as an install: the most for each single wait of
    /// an agent but `health_seconds`.
    pub helper_seconds: u64,
    /// For an inspection before or after an install or after a roll-back, with its retries, the
    /// time between two of them, and the most for one.
    pub inspect_seconds: u64,
    pub inspect_every_seconds: u64,
    pub inspect_once_seconds: u64,
    /// A daemon that started and is not ready for so long has failed. One roll waits
    /// no longer than `health_seconds` for it.
    pub ready_seconds: u64,
    /// One request to another unit, a health question too.
    pub ask_seconds: u64,
    /// The health command of a unit that is no service.
    pub command_health_seconds: u64,
    /// The reboot helper.
    pub reboot_seconds: u64,
    /// One `install rights` of the service before an order, the hub's reload included. No
    /// wait of an agent, so `helper_seconds` does not bound it.
    pub rights_seconds: u64,
    /// Health has `behind` for a host that lacks a wanted version for longer.
    pub behind_seconds: u64,
    /// Between two looks for a new program of the service or the agent.
    pub binary_every_seconds: u64,
    /// Between two looks whether a command has ended, once its output has.
    pub exit_poll_milliseconds: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            warn: 0.5,
            pressure: 0.75,
            retire: 0.375,
            rest: 0.25,
            attempts: 8,
            landings: 2,
            dropped: 16,
            asks: 64,
            overrides: 64,
            requests: 512,
            signed: 1024,
            restarts: 16,
            interruptions: 10,
            health_every_seconds: 2,
            health_seconds: 300,
            health_restored_seconds: 30,
            takeover_seconds: 10_800,
            own_end_seconds: 120,
            authorisation_seconds: 30,
            missing_round_seconds: 900,
            fetch_save_seconds: 60,
            fetch_tries: 3,
            helper_seconds: 600,
            inspect_seconds: 150,
            inspect_every_seconds: 5,
            inspect_once_seconds: 15,
            ready_seconds: 120,
            ask_seconds: 30,
            command_health_seconds: 30,
            reboot_seconds: 30,
            rights_seconds: 120,
            behind_seconds: 3600,
            binary_every_seconds: 30,
            exit_poll_milliseconds: 20,
        }
    }
}
impl std::fmt::Display for Limits {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let all = json!(self);
        let all = all.as_object().into_iter().flatten();
        let all: Vec<_> = all.map(|(key, value)| format!("{key} {value}")).collect();
        f.write_str(&all.join(", "))
    }
}
impl Limits {
    pub fn bytes(share: f64) -> usize {
        (share * MAX_DOC_BYTES as f64) as usize
    }

    pub(crate) fn helper_wait(&self) -> Duration {
        Duration::from_secs(self.helper_seconds)
    }
    pub(crate) fn inspect_once(&self) -> Duration {
        Duration::from_secs(self.inspect_once_seconds)
    }
    pub(crate) fn ask_wait(&self) -> Duration {
        Duration::from_secs(self.ask_seconds)
    }
    pub(crate) fn command_health(&self) -> Duration {
        Duration::from_secs(self.command_health_seconds)
    }
    pub(crate) fn reboot_wait(&self) -> Duration {
        Duration::from_secs(self.reboot_seconds)
    }
    pub(crate) fn rights_wait(&self) -> Duration {
        Duration::from_secs(self.rights_seconds)
    }
    pub(crate) fn binary_every(&self) -> Duration {
        Duration::from_secs(self.binary_every_seconds)
    }
    pub(crate) fn exit_poll(&self) -> Duration {
        Duration::from_millis(self.exit_poll_milliseconds)
    }

    fn check(&self) -> Result<()> {
        let most = round::ADMIT_LIMIT as f64 / MAX_DOC_BYTES as f64;
        ensure!(
            0.0 < self.rest
                && self.rest < self.retire
                && self.retire < self.warn
                && self.warn < self.pressure
                && self.pressure <= most,
            "expected 0 < rest {} < retire {} < warn {} < pressure {} <= {most:.3}",
            self.rest,
            self.retire,
            self.warn,
            self.pressure
        );
        for (key, n) in [
            ("attempts", self.attempts),
            ("landings", self.landings),
            ("dropped", self.dropped),
            ("asks", self.asks),
            ("overrides", self.overrides),
            ("requests", self.requests),
            ("signed", self.signed),
            ("restarts", self.restarts),
            ("interruptions", self.interruptions),
            ("fetch_tries", self.fetch_tries),
        ] {
            ensure!(n > 0, "{key} must be at least 1");
        }
        let (every, restored) = (self.health_every_seconds, self.health_restored_seconds);
        let most = self.health_seconds;
        ensure!(
            0 < every && every <= restored && restored <= most,
            "expected 0 < health_every_seconds {every} <= health_restored_seconds {restored} <= health_seconds {most}"
        );
        let (wait, inspect) = (self.helper_seconds, self.inspect_seconds);
        let day = MISSING_MOST.as_secs();
        for (key, n, most) in [
            ("helper_seconds", wait, day),
            ("own_end_seconds", self.own_end_seconds, wait),
            ("authorisation_seconds", self.authorisation_seconds, wait),
            ("inspect_seconds", inspect, wait),
            ("inspect_every_seconds", self.inspect_every_seconds, inspect),
            ("inspect_once_seconds", self.inspect_once_seconds, inspect),
            ("ask_seconds", self.ask_seconds, wait),
            ("command_health_seconds", self.command_health_seconds, wait),
            ("reboot_seconds", self.reboot_seconds, wait),
            (
                "rights_seconds",
                self.rights_seconds,
                self.missing_round_seconds,
            ),
            ("ready_seconds", self.ready_seconds, day),
            ("takeover_seconds", self.takeover_seconds, day),
            ("behind_seconds", self.behind_seconds, day),
            ("exit_poll_milliseconds", self.exit_poll_milliseconds, 1000),
        ] {
            ensure!(0 < n && n <= most, "expected 0 < {key} {n} <= {most}");
        }
        // An agent ends for its new program at the second look that shows it. Else each
        // roll of deploy itself is taken back.
        let (looks, end) = (self.binary_every_seconds, self.own_end_seconds.max(most));
        ensure!(
            0 < looks && looks <= end / 2,
            "expected 0 < binary_every_seconds {looks} <= half of {end}, the time for an agent to end"
        );
        // An agent at work must report well within the limit, or its healthy
        // flight could be ended.
        let (missing, fetch) = (self.missing_round_seconds, self.fetch_save_seconds);
        let least = wait.max(most);
        let least = least.saturating_add(MISSING_MARGIN.as_secs());
        ensure!(
            0 < fetch
                && least.saturating_add(fetch) <= missing
                && missing <= MISSING_MOST.as_secs(),
            "expected fetch_save_seconds {fetch} > 0 and {least} + {fetch} <= missing_round_seconds {missing} <= {}",
            MISSING_MOST.as_secs()
        );
        // No prune shortens these, so they must fit when they are full.
        let full = self.requests as f64 * REQUEST_BYTES
            + self.signed as f64 * SIGNED_BYTES
            + (self.asks as f64 + self.overrides as f64) * ROLL_BYTES;
        ensure!(
            full <= self.warn * MAX_DOC_BYTES as f64,
            "requests, signed, asks and overrides can fill {full} bytes, more than warn {}",
            self.warn
        );
        Ok(())
    }

    fn read(file: Option<&Path>, rules: Option<&Value>) -> Result<Self> {
        #[derive(Deserialize)]
        struct Table {
            #[serde(rename = "host")]
            _host: IgnoredAny,
            #[serde(default)]
            limits: toml::Table,
        }
        let mut all = json!(Self::default());
        if let Some(path) = file {
            let table: Table = load_table(path)?;
            for (key, value) in table.limits {
                let slot = all
                    .get_mut(&key)
                    .with_context(|| format!("unknown limit {key}"))?;
                *slot = json!(value);
                serde_json::from_value::<Self>(all.clone())
                    .ok()
                    .with_context(|| format!("wrong type of value for {key}"))?;
            }
        }
        if let Some(rules) = rules {
            let overrides = rules
                .as_object()
                .context("rules deploy.limits must be an object")?;
            for (key, value) in overrides {
                let Some(slot) = all.get_mut(key) else {
                    continue;
                };
                ensure!(
                    value.as_u64().is_none_or(|n| n <= u32::MAX.into()),
                    "rules deploy.limits.{key} exceeds its maximum"
                );
                *slot = value.clone();
            }
        }
        let limits: Self = serde_json::from_value(all)
            .map_err(|_| anyhow::anyhow!("wrong type of value in rules deploy.limits"))?;
        limits.check()?;
        Ok(limits)
    }
}

/// The figures in force in one process, for the parts of it that hold no document. Who
/// refreshes the effective limits sets them.
#[derive(Clone)]
pub struct Live(Arc<watch::Sender<Limits>>);
impl Default for Live {
    fn default() -> Self {
        Self(Arc::new(watch::Sender::new(Limits::default())))
    }
}
impl Live {
    pub fn get(&self) -> Limits {
        *self.0.borrow()
    }
    pub(crate) fn set(&self, limits: Limits) {
        self.0.send_if_modified(|now| {
            let changed = *now != limits;
            *now = limits;
            changed
        });
    }
    /// For a wait that a new figure must reach before it is over.
    pub(crate) fn changes(&self) -> watch::Receiver<Limits> {
        self.0.subscribe()
    }
}

#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
#[serde(default)]
pub struct InForce {
    #[serde(flatten)]
    pub values: Limits,
    /// Why the current settings were refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}
impl std::ops::Deref for InForce {
    type Target = Limits;
    fn deref(&self) -> &Limits {
        &self.values
    }
}
impl InForce {
    /// Take the effective figures, or keep the last good ones. True means that
    /// the document no longer shows what is in force.
    #[must_use]
    pub(crate) fn refresh(
        &mut self,
        file: Option<&Path>,
        rules: Result<Option<hgl_ai_kit::Doc>, HubError>,
    ) -> bool {
        let before = self.clone();
        let limits = rules
            .map_err(|_| anyhow::anyhow!("cannot read deployment rules"))
            .and_then(|doc| {
                let deploy = doc.as_ref().and_then(|d| d.value.get("deploy"));
                let overrides = match deploy {
                    Some(value) => value
                        .as_object()
                        .context("rules deploy must be an object")?
                        .get("limits"),
                    None => None,
                };
                Limits::read(file, overrides)
            });
        match limits {
            Ok(values) => {
                if values != self.values {
                    tracing::info!(%values, "new limits are in force");
                }
                *self = Self {
                    values,
                    refused: None,
                };
            }
            Err(e) => {
                // Another version can have saved figures that do not hold here.
                if self.values.check().is_err() {
                    self.values = Limits::default();
                }
                let why: String = e.to_string().chars().take(200).collect();
                if self.refused.as_ref() != Some(&why) {
                    tracing::warn!(%why, values = %self.values, "kept the last good limits");
                }
                self.refused = Some(why);
            }
        }
        *self != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(limits: &str) -> Result<Limits> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.toml");
        std::fs::write(&path, format!("[deploy]\nhost = 'demo'\n{limits}")).unwrap();
        Limits::read(Some(&path), None)
    }

    #[test]
    fn a_file_changes_only_the_limits_that_it_names() {
        assert_eq!(read("").unwrap(), Limits::default());
        let limits = read("[deploy.limits]\nasks = 3\nwarn = 0.6\n").unwrap();
        let expected = Limits {
            asks: 3,
            warn: 0.6,
            ..Default::default()
        };
        assert_eq!(limits, expected);
        assert!(limits.to_string().contains("asks 3, "), "{limits}");
    }

    #[test]
    fn limits_that_do_not_hold_together_are_refused() {
        for (limits, why) in [
            ("rest = 0.0", "0 < rest 0 "),
            ("rest = 0.4", "rest 0.4 < retire 0.375"),
            ("retire = 0.5", "retire 0.5 < warn 0.5"),
            ("warn = 0.8", "warn 0.8 < pressure 0.75"),
            ("pressure = 0.95", "pressure 0.95 <= 0.926"),
            ("pressure = nan", "pressure"),
            ("warn = 'half'", "wrong type of value for warn"),
            ("attempts = 0", "attempts must be at least 1"),
            ("overrides = 0", "overrides must be at least 1"),
            ("fetch_tries = 0", "fetch_tries must be at least 1"),
            ("restarts = -1", "wrong type of value for restarts"),
            ("signed = 100000", "more than warn 0.5"),
            ("asks = 9000000000000000000", "more than warn 0.5"),
            ("ask = 3", "unknown limit ask"),
            ("health_every_seconds = 0", "0 < health_every_seconds 0"),
            (
                "health_every_seconds = 31",
                "health_every_seconds 31 <= health_restored_seconds 30",
            ),
            (
                "health_restored_seconds = 301",
                "health_restored_seconds 301 <= health_seconds 300",
            ),
            ("health_seconds = 29", "30 <= health_seconds 29"),
            // Then it is the longest wait of the agent.
            (
                "health_seconds = 721",
                "841 + 60 <= missing_round_seconds 900",
            ),
            (
                "missing_round_seconds = 779",
                "720 + 60 <= missing_round_seconds 779",
            ),
            (
                "missing_round_seconds = 90000",
                "missing_round_seconds 90000 <= 86400",
            ),
            ("own_end_seconds = 0", "0 < own_end_seconds 0 <= 600"),
            ("own_end_seconds = 601", "0 < own_end_seconds 601 <= 600"),
            (
                "authorisation_seconds = 0",
                "0 < authorisation_seconds 0 <= 600",
            ),
            (
                "authorisation_seconds = 601",
                "0 < authorisation_seconds 601 <= 600",
            ),
            ("fetch_save_seconds = 0", "fetch_save_seconds 0 > 0"),
            ("fetch_save_seconds = 181", "720 + 181 <= "),
            // The other waits follow it.
            ("helper_seconds = 0", "0 < helper_seconds 0 <= 86400"),
            ("helper_seconds = 100", "own_end_seconds 120 <= 100"),
            (
                "helper_seconds = 721",
                "841 + 60 <= missing_round_seconds 900",
            ),
            ("inspect_seconds = 601", "inspect_seconds 601 <= 600"),
            (
                "inspect_every_seconds = 151",
                "inspect_every_seconds 151 <= 150",
            ),
            (
                "inspect_once_seconds = 151",
                "inspect_once_seconds 151 <= 150",
            ),
            ("ask_seconds = 0", "0 < ask_seconds 0 <= 600"),
            (
                "command_health_seconds = 601",
                "command_health_seconds 601 <= 600",
            ),
            ("reboot_seconds = 601", "reboot_seconds 601 <= 600"),
            ("rights_seconds = 0", "0 < rights_seconds 0"),
            ("rights_seconds = 901", "rights_seconds 901 <= 900"),
            ("ready_seconds = 0", "0 < ready_seconds 0"),
            ("takeover_seconds = 0", "0 < takeover_seconds 0"),
            (
                "takeover_seconds = 86401",
                "takeover_seconds 86401 <= 86400",
            ),
            ("behind_seconds = 0", "0 < behind_seconds 0"),
            (
                "binary_every_seconds = 151",
                "binary_every_seconds 151 <= half of 300",
            ),
            ("exit_poll_milliseconds = 0", "0 < exit_poll_milliseconds 0"),
        ] {
            let error = read(&format!("[deploy.limits]\n{limits}\n")).unwrap_err();
            assert!(error.to_string().contains(why), "{limits}: {error}");
        }
        // Good before `rights_seconds` came, which no figure of an agent bounds.
        let short = "helper_seconds = 90\nown_end_seconds = 90\ninspect_seconds = 90\n";
        read(&format!("[deploy.limits]\n{short}")).unwrap();
        // Each threshold is out of place alone, and in place together.
        read("[deploy.limits]\nrest = 0.4\nretire = 0.5\nwarn = 0.6\npressure = 0.9\n").unwrap();
    }

    /// A limit of a wait that grows past this fails here, and does not make a host at
    /// work look gone (hgl-ai#3012).
    #[test]
    fn no_single_wait_of_an_agent_comes_near_a_missing_round() {
        let limits = Limits::default();
        let missing = Duration::from_secs(limits.missing_round_seconds);
        let fetch = Duration::from_secs(limits.fetch_save_seconds);
        let health = Duration::from_secs(limits.health_seconds);
        let own = Duration::from_secs(limits.own_end_seconds);
        let inspect = Duration::from_secs(limits.inspect_seconds);
        for wait in [inspect, health, own, fetch + limits.ask_wait()] {
            assert!(wait <= limits.helper_wait(), "{wait:?}");
        }
        assert!(limits.helper_wait() + fetch + MISSING_MARGIN <= missing);
    }

    #[test]
    fn a_refused_file_keeps_the_last_good_limits_and_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.toml");
        let write = |text: &str| std::fs::write(&path, text).unwrap();
        let mut limits = InForce::default();
        write("[deploy]\nhost = 'demo'\nlimits = { asks = 3 }\n");
        assert!(limits.refresh(Some(&path), Ok(None)) && !limits.refresh(Some(&path), Ok(None)));
        assert_eq!((limits.asks, &limits.refused), (3, &None));
        for (text, why) in [
            ("", "missing key `host`"),
            (
                "[deploy]\nhost = 'demo'\ncredential = 'secret",
                "cannot parse at line 3, column ",
            ),
            ("[deploy]\nhost = 'demo'\nlimits = { asks = 0 }\n", "asks"),
        ] {
            write(text);
            // As after a restart: only the document is left.
            limits = serde_json::from_value(json!(limits)).unwrap();
            assert!(
                limits.refresh(Some(&path), Ok(None)) && !limits.refresh(Some(&path), Ok(None))
            );
            assert_eq!(limits.asks, 3);
            let refused = limits.refused.as_ref().unwrap();
            assert!(refused.contains(why), "{refused}");
            assert!(!refused.contains("secret") && !refused.contains("host.toml"));
        }
        std::fs::remove_file(&path).unwrap();
        assert!(limits.refresh(Some(&path), Ok(None)));
        assert!(limits.refused.as_ref().unwrap().contains("cannot read"));
        limits.values.asks = 0;
        assert!(limits.refresh(Some(&path), Ok(None)));
        assert_eq!(limits.values, Limits::default());
        write("[deploy]\nhost = 'demo'\n");
        assert!(limits.refresh(Some(&path), Ok(None)));
        assert_eq!(limits, InForce::default());
    }

    #[test]
    fn a_refusal_never_leaks_values_or_the_file_path() {
        const SECRET: &str = "SECRETMARK";
        #[derive(Debug, Deserialize, PartialEq)]
        enum Mode {
            Fast,
        }
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Typed {
            #[serde(rename = "host")]
            _host: IgnoredAny,
            #[serde(default)]
            count: usize,
            #[serde(default)]
            mode: Option<Mode>,
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("host.toml");
        let path_str = path.to_str().unwrap();
        let write = |text: &str| std::fs::write(&path, text).unwrap();
        let check = |error: &str, why: &str| {
            assert!(error.contains(why), "{error}");
            assert!(!error.contains(SECRET), "leaked secret: {error}");
            assert!(!error.contains("host.toml"), "leaked filename: {error}");
            assert!(!error.contains(path_str), "leaked path: {error}");
            assert!(!error.contains('\n'), "multiline refusal: {error}");
        };

        write("[deploy]\nhost = 'demo'\ncount = 1\nmode = 'Fast'\n");
        let ok: Typed = load_table(&path).unwrap();
        assert_eq!((ok.count, ok.mode), (1, Some(Mode::Fast)));

        // Malformed TOML syntax with a secret sentinel.
        for (text, why) in [
            (
                "[deploy]\nhost = 'demo'\nbroken line SECRETMARK\n",
                "cannot parse at line 3, column ",
            ),
            (
                "[deploy]\nhost = 'demo'\ncredential = \"SECRETMARK\n",
                "cannot parse at line 3, column ",
            ),
            (
                "[deploy]\nhost = 'demo'\nkey = 1\nkey = \"SECRETMARK\"\n",
                "cannot parse at line ",
            ),
            (
                "[deploy]\nhost = 'demo'\nn = 12SECRETMARK\n",
                "cannot parse at line 3, column ",
            ),
        ] {
            write(text);
            let err = load_table::<Typed>(&path).unwrap_err().to_string();
            check(&err, why);
            let mut limits = InForce::default();
            assert!(limits.refresh(Some(&path), Ok(None)));
            check(limits.refused.as_ref().unwrap(), why);
        }

        // Wrong-type, unknown-variant, unknown-key and non-table [deploy] values
        // carrying a secret sentinel.
        for (text, why) in [
            (
                "[deploy]\nhost = 'demo'\ncount = \"SECRETMARK\"\n",
                "cannot parse: a value of the wrong type, in `count`",
            ),
            (
                "[deploy]\nhost = 'demo'\nmode = \"SECRETMARK\"\n",
                "cannot parse: a value that is not accepted, in `mode`",
            ),
            (
                "[deploy]\nhost = 'demo'\nunknown_key = \"SECRETMARK\"\n",
                "cannot parse: unknown key `unknown_key`",
            ),
            ("deploy = \"SECRETMARK\"\n", "[deploy] is not a table"),
        ] {
            write(text);
            let err = load_table::<Typed>(&path).unwrap_err().to_string();
            check(&err, why);
        }

        // Wrong-type [deploy] limits and requests tables.
        for (text, why) in [
            (
                "[deploy]\nhost = 'demo'\nlimits = \"SECRETMARK\"\n",
                "cannot parse: a value of the wrong type, in `limits`",
            ),
            (
                "[deploy]\nhost = 'demo'\n[deploy.limits]\nasks = \"SECRETMARK\"\n",
                "wrong type of value for asks",
            ),
        ] {
            write(text);
            let mut limits = InForce::default();
            assert!(limits.refresh(Some(&path), Ok(None)));
            check(limits.refused.as_ref().unwrap(), why);
        }

        write("[deploy]\nhost = 'demo'\n[deploy.requests]\nclosed = \"SECRETMARK\"\n");
        let mut plan = Plan::default();
        plan.take_settings(&path);
        check(
            plan.settings_error.as_ref().unwrap(),
            "cannot parse: a value of the wrong type, in `requests.closed`",
        );

        std::fs::remove_file(&path).unwrap();
        let err = load_table::<Typed>(&path).unwrap_err().to_string();
        check(&err, "cannot read: ");
    }
}
