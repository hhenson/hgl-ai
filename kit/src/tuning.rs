//! The figures of the bridge that a host may set, in `[bridge.tuning]` of its host file:
//! the defaults, the rules and what these rest on. One type for the bridge, which reads
//! them at each beat, and for install, which checks them before a stage writes them.
//!
//! From `units/bridge/src/tuning.rs` (hgl-ai#7222).

use std::time::Duration;

use chrono::TimeDelta;
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::hub::nats::ACK_WAIT;
use crate::redact::single_line;
use crate::service::alive::BEATS;
use crate::settings::{ConfigError, Result, table_fault};
use crate::way::Alive;

/// The bridge's beat, in seconds.
pub const BEAT_S: u32 = 30;
/// The least `seat_lease_s`: for so long a bridge takes its own seat as held.
pub const LEAST_LEASE_S: u32 = 120;
/// The most `wait_receipts`. The receipts share the seat's document, and its limit, with
/// all else in it.
pub const MOST_RECEIPTS: u32 = 64;
/// The most `load_volumes`. Each look at a volume has a thread of its own.
pub const MOST_VOLUMES: u32 = 64;

/// The least `note_reader_idle_s`, 14 days: longer than a task waits.
pub const LEAST_NOTE_READER_IDLE_S: u32 = 14 * 24 * HOUR_S;

const HOUR_S: u32 = 3600;
/// The key that is taken and is no figure.
const NO_EFFECT: &str = "held_notes";
/// The most of an unknown key that an error shows.
const MOST_KEY_BYTES: usize = 64;

/// Whole seconds, or beats of [`BEAT_S`]. None may be 0. Reading it by serde alone does
/// not check the rules: [`Tuning::from_table`] does, or [`Tuning::valid`] after it.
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
    /// The hub removes a seat's note reader that no bridge has pulled from for this
    /// long. At least [`LEAST_NOTE_READER_IDLE_S`].
    pub note_reader_idle_s: u32,
    /// What a bound worker does now is stated at once when it changes, and
    /// again after this many beats without a change. Every reader of the event
    /// pays for each.
    pub state_beats: u32,
    /// A control seat repeats its unchanged state after this many seconds.
    pub seat_alive_s: u32,
    /// A late note for a clearing that is not marked yet is looked at again
    /// after this.
    pub late_note_s: u32,
    /// A control seat's call that the hub did not answer is made again after
    /// this. At most a beat, for the lease ends two beats after a missed one.
    pub hub_retry_s: u32,
    /// A control seat that another host serves is taken over, or its document
    /// written, only once that host has not written it for this long. At least
    /// [`LEAST_LEASE_S`].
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
    pub held_notes: IgnoredAny,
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

impl Default for Tuning {
    fn default() -> Self {
        Self {
            close_again_s: 30,
            debt_retry_s: HOUR_S,
            quiet_beats: 10,
            note_reader_idle_s: LEAST_NOTE_READER_IDLE_S,
            state_beats: 20,
            seat_alive_s: 600,
            late_note_s: 30,
            hub_retry_s: 2,
            seat_lease_s: LEAST_LEASE_S,
            usage_every_s: 900,
            usage_min_s: 60,
            usage_limit_s: 300,
            usage_age_s: HOUR_S,
            held_notes: IgnoredAny,
            return_after_s: 1,
            load_every_s: 30,
            load_history_every_s: 600,
            load_history_s: 86400,
            load_history_rows: 288,
            load_volumes: 8,
            load_silent_after: Alive::SILENT_AFTER as u32,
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

macro_rules! tuning_fields {
    ($($field:ident),+ $(,)?) => {
        fn rows(&self) -> [(&'static str, u32); 30] {
            [$((stringify!($field), self.$field)),+]
        }

        /// Apply the optional values returned by `value_for` and validate the result.
        ///
        /// The callback receives each numeric field name in display order. Return
        /// `None` for a missing override or a field that must stay host-local.
        pub fn with_overrides(
            mut self,
            mut value_for: impl FnMut(&'static str) -> Option<u32>,
        ) -> Result<Self> {
            $(
                if let Some(value) = value_for(stringify!($field)) {
                    self.$field = value;
                }
            )+
            self.valid()
        }
    };
}

impl Tuning {
    /// The figures of `[bridge.tuning]`; `None`, where the host file has no such table,
    /// gives the defaults. An error names the key and never the file's value.
    pub fn from_table(table: Option<&toml::Value>) -> Result<Self> {
        let Some(table) = table else {
            return Ok(Self::default());
        };
        let Some(keys) = table.as_table() else {
            return Err(invalid("is not a table"));
        };
        // From the table itself: the parser quotes a key so that its end is not certain.
        let rows = Self::default().rows();
        let known = |key: &str| key == NO_EFFECT || rows.iter().any(|(name, _)| *name == key);
        if let Some(key) = keys.keys().find(|key| !known(key)) {
            let key = single_line(key, MOST_KEY_BYTES);
            return Err(invalid(&format!("unknown key \"{key}\"")));
        }
        let read: std::result::Result<Self, toml::de::Error> = table.clone().try_into();
        read.map_err(|error| invalid(&table_fault(&error)))?.valid()
    }

    /// The figures where they hold the rules. An error names the key and never its value.
    pub fn valid(self) -> Result<Self> {
        let zero = self.rows().into_iter().find(|(_, value)| *value == 0);
        let wrong = if let Some((key, _)) = zero {
            format!("{key} is 0")
        } else if self.hub_retry_s > BEAT_S {
            format!("hub_retry_s is over {BEAT_S}, the beat")
        } else if self.seat_lease_s < LEAST_LEASE_S {
            format!("seat_lease_s is under {LEAST_LEASE_S}, so a seat could have two bridges")
        } else if self.note_reader_idle_s < LEAST_NOTE_READER_IDLE_S {
            format!("note_reader_idle_s is under {LEAST_NOTE_READER_IDLE_S}, 14 days")
        } else if self.return_after() > ACK_WAIT {
            // The next start keeps the order of what came before it for no longer.
            format!(
                "return_after_s is over {}, the hub's wait for an acknowledgement",
                ACK_WAIT.as_secs()
            )
        } else if self.load_every_s > self.load_history_every_s {
            "load_every_s is over load_history_every_s, so a row would have no sample".into()
        } else if self.load_history_s.div_ceil(self.load_history_every_s) > self.load_history_rows {
            "load_history_s is over load_history_rows times load_history_every_s".into()
        } else if self.load_volumes > MOST_VOLUMES {
            format!("load_volumes is over {MOST_VOLUMES}")
        } else if !BEATS.contains(&u64::from(self.load_silent_after)) {
            format!(
                "load_silent_after is not from {} to {}",
                BEATS.start(),
                BEATS.end()
            )
        } else if self.wait_receipts > MOST_RECEIPTS {
            format!("wait_receipts is over {MOST_RECEIPTS}")
        } else {
            return Ok(self);
        };
        Err(invalid(&wrong))
    }

    tuning_fields! {
        close_again_s,
        debt_retry_s,
        quiet_beats,
        note_reader_idle_s,
        state_beats,
        seat_alive_s,
        late_note_s,
        hub_retry_s,
        seat_lease_s,
        usage_every_s,
        usage_min_s,
        usage_limit_s,
        usage_age_s,
        return_after_s,
        load_every_s,
        load_history_every_s,
        load_history_s,
        load_history_rows,
        load_volumes,
        load_silent_after,
        host_every_s,
        hub_store_wait_s,
        hub_store_answer_bytes,
        volume_wait_s,
        helper_report_s,
        repositories_every_s,
        repositories_wait_s,
        tree_limit_s,
        override_wait_s,
        wait_receipts,
    }

    pub fn override_wait(&self) -> TimeDelta {
        TimeDelta::seconds(self.override_wait_s.into())
    }

    pub fn close_again(&self) -> TimeDelta {
        TimeDelta::seconds(self.close_again_s.into())
    }

    pub fn debt_retry(&self) -> TimeDelta {
        TimeDelta::seconds(self.debt_retry_s.into())
    }

    pub fn return_after(&self) -> Duration {
        Duration::from_secs(self.return_after_s.into())
    }

    pub fn note_reader_idle(&self) -> Duration {
        Duration::from_secs(self.note_reader_idle_s.into())
    }

    pub fn hub_retry(&self) -> TimeDelta {
        TimeDelta::seconds(self.hub_retry_s.into())
    }

    pub fn seat_lease(&self) -> TimeDelta {
        TimeDelta::seconds(self.seat_lease_s.into())
    }

    pub fn seat_alive(&self) -> TimeDelta {
        TimeDelta::seconds(self.seat_alive_s.into())
    }

    pub fn host_every(&self) -> TimeDelta {
        TimeDelta::seconds(self.host_every_s.into())
    }

    pub fn late_note(&self) -> Duration {
        Duration::from_secs(self.late_note_s.into())
    }
}

/// Each figure with its key, for the health check and the log.
impl std::fmt::Display for Tuning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let rows = self.rows().map(|(key, value)| format!("{key} {value}"));
        f.write_str(&rows.join(", "))
    }
}

fn invalid(why: &str) -> ConfigError {
    ConfigError::Invalid(format!("[bridge.tuning] {why}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `text` is what `[bridge.tuning]` holds.
    fn read(text: &str) -> Result<Tuning> {
        let table: toml::Table = toml::from_str(text).unwrap();
        Tuning::from_table(Some(&toml::Value::Table(table)))
    }

    #[test]
    fn the_defaults_hold_the_rules() {
        let tuning = Tuning::default();
        assert_eq!(tuning.valid().unwrap(), tuning);
        assert_eq!(Tuning::from_table(None).unwrap(), tuning);
        assert_eq!(read("").unwrap(), tuning);
    }

    #[test]
    fn control_seat_seconds_are_independent_of_worker_beats() {
        let workers = read("state_beats = 3").unwrap();
        assert_eq!(workers.seat_alive(), TimeDelta::seconds(600));

        let seats = read("seat_alive_s = 47").unwrap();
        assert_eq!(seats.seat_alive(), TimeDelta::seconds(47));
        assert_eq!(seats.state_beats, 20);
    }

    #[test]
    fn each_figure_is_shown_and_may_not_be_0() {
        // The parser's error lists every key that the type takes.
        let error = toml::from_str::<Tuning>("other = 1").unwrap_err();
        let quoted = error.message().split('`').skip(1).step_by(2);
        let keys: Vec<&str> = quoted
            .filter(|key| !["other", NO_EFFECT].contains(key))
            .collect();
        assert_eq!(keys, Tuning::default().rows().map(|(key, _)| key));
        let defaults = Tuning::default();
        let mut visited = Vec::new();
        let unchanged = defaults
            .with_overrides(|key| {
                visited.push(key);
                None
            })
            .unwrap();
        assert_eq!(visited, keys);
        assert_eq!(unchanged, defaults);

        let shown = defaults.to_string();
        for key in keys {
            assert!(shown.contains(&format!("{key} ")), "{key}: {shown}");
            let said = read(&format!("{key} = 0")).unwrap_err().to_string();
            assert_eq!(
                said,
                format!("invalid settings: [bridge.tuning] {key} is 0")
            );
            let overridden = defaults.with_overrides(|name| (name == key).then_some(0));
            assert_eq!(overridden.unwrap_err().to_string(), said);
        }
    }

    #[test]
    fn overrides_are_validated_together_on_top_of_host_values() {
        let host = read("quiet_beats = 3\noverride_wait_s = 20").unwrap();
        let overlaid = host
            .with_overrides(|key| match key {
                "load_every_s" | "load_history_every_s" => Some(900),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            overlaid,
            Tuning {
                load_every_s: 900,
                load_history_every_s: 900,
                ..host
            }
        );
        let error = host
            .with_overrides(|key| (key == "load_every_s").then_some(900))
            .unwrap_err();
        assert!(error.to_string().contains("load_every_s is over"));
    }

    #[test]
    fn a_host_sets_figures_up_to_their_bounds() {
        for good in [
            "quiet_beats = 3",
            "seat_alive_s = 1",
            "seat_alive_s = 4294967295",
            "hub_retry_s = 30",
            "seat_lease_s = 120",
            "seat_lease_s = 121",
            "note_reader_idle_s = 1209600",
            "note_reader_idle_s = 1209601",
            "return_after_s = 300",
            "load_every_s = 600",
            "load_history_every_s = 300",
            "load_history_s = 172800",
            "load_history_rows = 144",
            "load_history_s = 600000\nload_history_rows = 1000",
            "load_volumes = 64",
            "load_silent_after = 2",
            "load_silent_after = 100",
            "wait_receipts = 64",
        ] {
            let shown = read(good).unwrap().to_string();
            for line in good.lines() {
                let figure = line.replace(" = ", " ");
                assert!(shown.split(", ").any(|row| row == figure), "{shown}");
            }
        }
        // An older host file can set this one, which has no effect any more.
        for old in ["held_notes = 1", "held_notes = 'x'"] {
            assert_eq!(read(old).unwrap(), Tuning::default());
        }
    }

    #[test]
    fn a_figure_past_a_bound_is_refused_by_its_key() {
        for (bad, why) in [
            ("hub_retry_s = 31", "hub_retry_s is over 30"),
            ("seat_lease_s = 119", "seat_lease_s is under 120"),
            (
                "note_reader_idle_s = 1209599",
                "note_reader_idle_s is under 1209600",
            ),
            ("return_after_s = 301", "return_after_s is over 300"),
            ("load_every_s = 601", "load_every_s is over load_history"),
            ("load_history_every_s = 299", "load_history_s is over"),
            ("load_history_s = 172801", "load_history_s is over"),
            ("load_history_rows = 143", "load_history_s is over"),
            ("load_volumes = 65", "load_volumes is over 64"),
            ("load_silent_after = 1", "load_silent_after is not from 2"),
            ("load_silent_after = 101", "load_silent_after is not from 2"),
            ("wait_receipts = 65", "wait_receipts is over 64"),
        ] {
            let said = read(bad).unwrap_err().to_string();
            let why = format!("[bridge.tuning] {why}");
            assert!(said.contains(&why), "{bad}: {said}");
        }
    }

    #[test]
    fn an_unknown_key_is_named_whole_on_one_line() {
        for (key, shown) in [
            ("quite_beats", "quite_beats"),
            ("\"bad key\"", "bad key"),
            ("\"quiet_beats`x\"", "quiet_beats`x"),
            ("\"a.b\"", "a.b"),
            ("\"\"", ""),
            (r#""a\"b""#, r#"a\"b"#),
            (r#""a\nb""#, r"a\nb"),
        ] {
            // Also beside a known key with a bad value.
            for rest in ["", "\nquiet_beats = \"SECRETMARK\""] {
                let error = read(&format!("{key} = \"SECRETMARK\"{rest}")).unwrap_err();
                let said = error.to_string();
                let why = format!("invalid settings: [bridge.tuning] unknown key \"{shown}\"");
                assert_eq!(said, why);
            }
        }
        let long = "k".repeat(1000);
        let said = read(&format!("{long} = 1")).unwrap_err().to_string();
        assert!(said.contains("unknown key \"kkk"), "{said}");
        assert!(said.len() < 200, "{said}");
    }

    #[test]
    fn an_error_names_the_key_and_no_value() {
        for (bad, key) in [
            ("quiet_beats = 'SECRETMARK'", "quiet_beats"),
            ("quiet_beats = ['SECRETMARK']", "quiet_beats"),
            ("quiet_beats = 9.75319", "quiet_beats"),
            ("quiet_beats = -75319", "quiet_beats"),
            ("quiet_beats = 4294975319", "quiet_beats"),
            ("quite_beats = 'SECRETMARK'", "quite_beats"),
            ("hub_retry_s = 75319", "hub_retry_s"),
            ("load_history_s = 4000075319", "load_history_s"),
            (
                "load_history_s = 4000000000\nload_history_rows = 75319",
                "load_history_s",
            ),
        ] {
            let error = read(bad).unwrap_err();
            let said = format!("{error} {error:?}");
            assert!(said.contains("[bridge.tuning]"), "{bad}: {said}");
            assert!(said.contains(key), "{bad}: {said}");
            assert!(!said.contains("SECRETMARK"), "{bad}: {said}");
            assert!(!said.contains("75319"), "{bad}: {said}");
        }
        let error = Tuning::from_table(Some(&"SECRETMARK".into())).unwrap_err();
        let said = format!("{error} {error:?}");
        assert!(said.contains("[bridge.tuning] is not a table"), "{said}");
        assert!(!said.contains("SECRETMARK"), "{said}");
    }
}
