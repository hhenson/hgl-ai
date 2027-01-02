//! Who goes first among the entries that can start: plain data and one pure function.
//! The caller decides which entries can start, and names the classes.

use serde::{Deserialize, Serialize};

use crate::clock::Time;

/// What a request or a record carries of an entry's rank.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rank {
    pub class: String,
    /// The task's priority.
    #[serde(default)]
    pub priority: bool,
    /// When it was asked, in JSON as RFC 3339 with its fraction of a second, which `key`
    /// compares too. Without it an entry never goes first by age, and goes last among its
    /// equals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked: Option<Time>,
}

/// The setting, which the caller reads from its live rules.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Setting {
    /// The classes, first to last. A class not listed comes after them. Empty: gates
    /// first, then fewer running gates, with neither priority nor age.
    pub order: Vec<String>,
    /// From this wait on, age goes before everything else.
    pub wait_minutes: u32,
}

/// Lower keys go first. Compare only keys made with the same setting and time.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key(Turn);

// The order of the variants and of their fields is the order of the turns.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Turn {
    Aged(Time),
    Ordinary {
        class: usize,
        no_priority: bool,
        running: usize,
        /// `None` sorts before a time, so this puts an entry without one last.
        no_time: bool,
        asked: Option<Time>,
    },
}

/// The key of one entry at `now`. For a gate `gate` is the number of running gates of its
/// repository, and for anything else `None`, which counts as 0. Equal keys keep the order
/// of arrival: sort stably, or take the first minimum.
pub fn key(rank: &Rank, setting: &Setting, now: Time, gate: Option<usize>) -> Key {
    let running = gate.unwrap_or(0);
    if setting.order.is_empty() {
        return Key(Turn::Ordinary {
            class: usize::from(gate.is_none()),
            no_priority: false,
            running,
            no_time: false,
            asked: None,
        });
    }
    let wait = chrono::Duration::minutes(setting.wait_minutes.into());
    if let Some(asked) = rank.asked
        && now.signed_duration_since(asked) >= wait
    {
        return Key(Turn::Aged(asked));
    }
    Key(Turn::Ordinary {
        class: setting
            .order
            .iter()
            .position(|class| *class == rank.class)
            .unwrap_or(setting.order.len()),
        no_priority: !rank.priority,
        running,
        no_time: rank.asked.is_none(),
        asked: rank.asked,
    })
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use serde_json::json;

    use super::*;

    const WAIT: u32 = 60;

    fn now() -> Time {
        crate::clock::parse_stamp("20270101T120000Z").unwrap()
    }

    fn setting(order: &[&str]) -> Setting {
        Setting {
            order: order.iter().map(|class| class.to_string()).collect(),
            wait_minutes: WAIT,
        }
    }

    /// An entry that has waited so many seconds.
    fn rank(class: &str, priority: bool, waited: i64) -> Rank {
        Rank {
            class: class.into(),
            priority,
            asked: Some(now() - Duration::seconds(waited)),
        }
    }

    /// The names in the order of their turns.
    fn sorted<'a>(
        setting: &Setting,
        mut line: Vec<(&'a str, Rank, Option<usize>)>,
    ) -> Vec<&'a str> {
        line.sort_by_key(|(_, rank, gate)| key(rank, setting, now(), *gate));
        line.into_iter().map(|(name, ..)| name).collect()
    }

    #[test]
    fn age_goes_before_class_and_the_oldest_first() {
        let line = vec![
            ("first class", rank("ready", true, 0), None),
            ("aged", rank("iterate", false, 3600), Some(9)),
            ("aged, priority", rank("ready", true, 3601), None),
            ("oldest", rank("other", false, 7200), Some(9)),
        ];
        assert_eq!(
            sorted(&setting(&["ready", "iterate"]), line),
            ["oldest", "aged, priority", "aged", "first class"]
        );
    }

    #[test]
    fn age_counts_from_the_exact_limit() {
        let setting = setting(&["ready", "iterate"]);
        let first = key(&rank("ready", true, 0), &setting, now(), None);
        let limit = i64::from(WAIT) * 60;
        let mut entry = rank("iterate", false, limit);
        assert!(key(&entry, &setting, now(), None) < first);
        entry.asked = entry.asked.map(|at| at + Duration::nanoseconds(1));
        assert!(key(&entry, &setting, now(), None) > first);
    }

    #[test]
    fn an_entry_without_a_time_never_goes_by_age() {
        let mut setting = setting(&["ready", "iterate"]);
        setting.wait_minutes = 0;
        let mut entry = rank("ready", true, 0);
        entry.asked = None;
        let aged = key(&rank("iterate", false, 0), &setting, now(), None);
        assert!(key(&entry, &setting, now(), None) > aged);
    }

    #[test]
    fn class_goes_before_priority_in_the_order_of_the_setting() {
        let line = || {
            vec![
                ("gate", rank("gate", true, 0), Some(0)),
                ("ready", rank("ready", false, 0), None),
            ]
        };
        assert_eq!(
            sorted(&setting(&["ready", "gate"]), line()),
            ["ready", "gate"]
        );
        assert_eq!(
            sorted(&setting(&["gate", "ready"]), line()),
            ["gate", "ready"]
        );
    }

    #[test]
    fn priority_goes_before_fewer_running_gates() {
        let line = vec![
            ("idle", rank("gate", false, 0), Some(0)),
            ("busy, priority", rank("gate", true, 0), Some(5)),
        ];
        assert_eq!(
            sorted(&setting(&["gate"]), line),
            ["busy, priority", "idle"]
        );
    }

    #[test]
    fn fewer_running_gates_go_before_the_time_asked_and_the_earliest_first() {
        let line = vec![
            ("busy", rank("gate", false, 50), Some(2)),
            ("light, later", rank("gate", false, 10), Some(1)),
            ("light, earlier", rank("gate", false, 40), Some(1)),
            ("idle", rank("gate", false, 0), Some(0)),
        ];
        assert_eq!(
            sorted(&setting(&["gate"]), line),
            ["idle", "light, earlier", "light, later", "busy"]
        );
    }

    #[test]
    fn an_entry_without_a_time_goes_last_among_its_equals() {
        let timeless = |priority| Rank {
            asked: None,
            ..rank("ready", priority, 0)
        };
        let line = vec![
            ("no time, first", timeless(false), None),
            ("no time, second", timeless(false), None),
            ("no time, priority", timeless(true), None),
            ("just asked", rank("ready", false, 0), None),
        ];
        assert_eq!(
            sorted(&setting(&["ready"]), line),
            [
                "no time, priority",
                "just asked",
                "no time, first",
                "no time, second"
            ]
        );
    }

    #[test]
    fn the_same_time_asked_keeps_arrival_order() {
        let line = vec![
            ("b", rank("ready", false, 10), None),
            ("a", rank("ready", false, 10), None),
            ("earlier", rank("ready", false, 11), None),
        ];
        assert_eq!(sorted(&setting(&["ready"]), line), ["earlier", "b", "a"]);
    }

    #[test]
    fn an_unlisted_class_comes_last() {
        let line = vec![
            ("unlisted", rank("other", true, 0), Some(0)),
            ("listed last", rank("gate", false, 0), Some(5)),
        ];
        assert_eq!(
            sorted(&setting(&["ready", "gate"]), line),
            ["listed last", "unlisted"]
        );
    }

    #[test]
    fn the_empty_order_knows_neither_class_nor_priority_nor_age() {
        let line = vec![
            ("ordinary", rank("ready", false, 0), None),
            ("ordinary, aged", rank("ready", true, 9000), None),
            ("gate", rank("gate", false, 0), Some(1)),
            ("gate, aged", rank("gate", true, 9000), Some(1)),
        ];
        assert_eq!(
            sorted(&setting(&[]), line),
            ["gate", "gate, aged", "ordinary", "ordinary, aged"]
        );
    }

    #[test]
    fn gates_run_first_in_ascending_repository_load() {
        let line = vec![
            ("ordinary", rank("", false, 0), None),
            ("busy", rank("", false, 0), Some(2)),
            ("light", rank("", false, 0), Some(1)),
            ("idle", rank("", false, 0), Some(0)),
        ];
        assert_eq!(
            sorted(&setting(&[]), line),
            ["idle", "light", "busy", "ordinary"]
        );
    }

    #[test]
    fn ties_keep_arrival_order() {
        let setting = setting(&[]);
        let line = vec![
            ("ordinary first", rank("", false, 0), None),
            ("b first", rank("", false, 0), Some(1)),
            ("a first", rank("", false, 0), Some(1)),
            ("b second", rank("", false, 0), Some(1)),
            ("ordinary second", rank("", false, 0), None),
        ];
        let first = line
            .iter()
            .min_by_key(|(_, rank, gate)| key(rank, &setting, now(), *gate));
        assert_eq!(first.map(|(name, ..)| *name), Some("b first"));
        assert_eq!(
            sorted(&setting, line),
            [
                "b first",
                "a first",
                "b second",
                "ordinary first",
                "ordinary second"
            ]
        );
    }

    #[test]
    fn a_rank_goes_through_json_and_back() {
        let full = rank("ready", true, 0);
        let value = serde_json::to_value(&full).unwrap();
        assert_eq!(
            value,
            json!({"class": "ready", "priority": true, "asked": "2027-01-01T12:00:00Z"})
        );
        assert_eq!(serde_json::from_value::<Rank>(value).unwrap(), full);

        let bare = Rank {
            class: "gate".into(),
            priority: false,
            asked: None,
        };
        let value = serde_json::to_value(&bare).unwrap();
        assert_eq!(value, json!({"class": "gate", "priority": false}));
        assert_eq!(serde_json::from_value::<Rank>(value).unwrap(), bare);
        assert_eq!(
            serde_json::from_value::<Rank>(json!({"class": "gate"})).unwrap(),
            bare
        );
    }

    #[test]
    fn a_fraction_of_a_second_keeps_its_turn_through_json() {
        let setting = setting(&["ready", "iterate"]);
        let limit = now() - Duration::minutes(WAIT.into());
        let at = |nanos| Rank {
            asked: Some(limit + Duration::nanoseconds(nanos)),
            ..rank("iterate", false, 0)
        };
        let back = |rank: &Rank| -> Rank {
            serde_json::from_str(&serde_json::to_string(rank).unwrap()).unwrap()
        };
        let turn = |rank: &Rank| key(rank, &setting, now(), None);
        // Just short of the limit, at it, and two within one second past it.
        let line = [at(1), at(0), at(-1), at(-2)];
        for rank in &line {
            assert_eq!(back(rank), *rank);
            assert_eq!(turn(&back(rank)), turn(rank));
        }
        assert!(turn(&back(&line[0])) > turn(&rank("ready", true, 0)));
        assert!(turn(&back(&line[1])) < turn(&rank("ready", true, 0)));
        assert!(turn(&back(&line[3])) < turn(&back(&line[2])));
    }
}
