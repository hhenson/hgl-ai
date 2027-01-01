//! Who goes first on this host (hgl-ai#8247): the builder's classes, and one order of the
//! kit's [`Rank`] for the builds that wait for a place and for the steps of the pool.
use hgl_ai_kit::{
    clock::Time,
    rank::{Key, Rank, Setting, key},
};
use serde_json::Value;

/// The classes in their usual order. Any other comes after them.
const CLASSES: [&str; 4] = ["gate", "ready", "artifact", "iterate"];
const GATE: &str = CLASSES[0];
const MAIN: &str = "main";

/// The rank of a build with this purpose, before its priority and its time are known.
pub(crate) fn of(purpose: &str) -> Rank {
    let class = match purpose {
        "release" => "artifact",
        other => other,
    };
    Rank {
        class: class.into(),
        priority: false,
        asked: None,
    }
}

/// The rank that the record of a build carries. One from before `rank` has it from its
/// purpose and `started_at`.
pub(crate) fn of_record(r: &Value) -> Rank {
    serde_json::from_value(r["rank"].clone()).unwrap_or_else(|_| Rank {
        asked: r["started_at"].as_str().and_then(crate::parse_stamp),
        ..of(r["purpose"].as_str().unwrap_or_default())
    })
}

/// The time of the ask in `asked`, by the envelope of its request.
pub(crate) fn asked_at(asked: &Value) -> Option<Time> {
    crate::parse_stamp(asked["request"]["env"]["time"].as_str()?)
}

/// Count the record `r` as asked `at`, and no later than now.
pub(crate) fn ask_at(r: &mut Value, at: Time, now: Time) {
    let mut rank = of_record(r);
    rank.asked = Some(at.min(now));
    r["rank"] = serde_json::json!(rank);
}

pub(crate) fn is_gate(rank: &Rank) -> bool {
    rank.class == GATE
}

pub(crate) fn is_main(rank: &Rank) -> bool {
    rank.class == MAIN
}

/// Lower goes first: after the gates of the repository the earliest ask. Equal places keep
/// the order of arrival.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Place {
    /// A build of main goes after all others, and never by its age.
    pub main: bool,
    key: Key,
    /// The earliest ask first, and one without a time last. The kit's key gets this with
    /// hgl-ai#8554, and then it goes here. With gates first alone arrival counts.
    asked: Option<(bool, Option<Time>)>,
}

/// `queue_order` and `queue_wait_minutes` of the live rules, for this host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Order(Setting);

impl Default for Order {
    fn default() -> Self {
        Self(Setting {
            order: CLASSES.map(String::from).into(),
            wait_minutes: 60,
        })
    }
}

impl Order {
    pub fn read(section: &Value, host: &str) -> Result<Self, String> {
        let Self(mut setting) = Self::default();
        let of_host = |name: &str| match section.get(name) {
            None => Ok(None),
            Some(hosts) => hosts
                .as_object()
                .map(|hosts| hosts.get(host).cloned())
                .ok_or_else(|| format!("{name} needs a table by host")),
        };
        if let Some(value) = of_host("queue_order")? {
            let order: Vec<String> =
                serde_json::from_value(value).map_err(|e| format!("queue_order: {e}"))?;
            let whole = order.len() == CLASSES.len()
                && CLASSES.iter().all(|c| order.iter().any(|o| o == c));
            if !order.is_empty() && !whole {
                return Err(
                    "queue_order needs gate, ready, artifact and iterate once each, or []".into(),
                );
            }
            setting.order = order;
        }
        if let Some(value) = of_host("queue_wait_minutes")? {
            setting.wait_minutes =
                serde_json::from_value(value).map_err(|e| format!("queue_wait_minutes: {e}"))?;
        }
        Ok(Self(setting))
    }

    /// Gates first, with neither class nor priority nor age.
    pub fn gates_only(&self) -> bool {
        self.0.order.is_empty()
    }

    pub fn wait_minutes(&self) -> u32 {
        self.0.wait_minutes
    }

    /// From when on its age puts it first.
    pub fn deadline(&self, rank: &Rank) -> Option<Time> {
        if self.gates_only() || is_main(rank) {
            return None;
        }
        rank.asked?
            .checked_add_signed(chrono::Duration::minutes(self.0.wait_minutes.into()))
    }

    /// `joined`: a gate waits for this build, so it goes as one. `running`: the gates of its
    /// repository that run here, which count for a gate alone. Without `now` no age counts.
    pub fn place(&self, rank: &Rank, joined: bool, running: usize, now: Option<Time>) -> Place {
        let main = is_main(rank);
        let gate = !main && (joined || is_gate(rank));
        let rank = Rank {
            class: if gate { GATE } else { &rank.class }.into(),
            priority: rank.priority && !main,
            asked: rank.asked,
        };
        // Nothing has waited at the earliest time there is.
        let now = now.filter(|_| !main).unwrap_or(Time::MIN_UTC);
        Place {
            main,
            key: key(&rank, &self.0, now, gate.then_some(running)),
            asked: (!self.gates_only()).then_some((rank.asked.is_none(), rank.asked)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at() -> Time {
        crate::parse_stamp("20261218T163500Z").unwrap()
    }

    #[test]
    fn configured_wait_is_per_host_and_empty_order_turns_it_off() {
        let section = json!({"queue_wait_minutes":{"a":5,"b":7},"queue_order":{"b":[]}});
        let rank = Rank {
            asked: Some(at()),
            ..of("ready")
        };
        let deadline = |host| Order::read(&section, host).unwrap().deadline(&rank);
        assert_eq!(deadline("a"), Some(at() + chrono::Duration::minutes(5)));
        assert_eq!(deadline("b"), None);
        assert_eq!(deadline("c"), Some(at() + chrono::Duration::minutes(60)));
    }

    #[test]
    fn main_goes_last_whatever_its_age_or_a_gate_that_joins_it() {
        let old = |purpose| Rank {
            priority: true,
            asked: Some(at() - chrono::Duration::days(1)),
            ..of(purpose)
        };
        for section in [json!({}), json!({"queue_order":{"a":[]}})] {
            let order = Order::read(&section, "a").unwrap();
            let main = order.place(&old("main"), true, 0, Some(at()));
            assert!(order.place(&of("custom"), false, 0, Some(at())) < main);
        }
    }

    #[test]
    fn the_time_asked_orders_equals_after_the_running_gates() {
        let order = Order::default();
        let place = |purpose, seconds: Option<i64>, running| {
            let asked = seconds.map(|s| at() - chrono::Duration::seconds(s));
            let rank = Rank {
                asked,
                ..of(purpose)
            };
            order.place(&rank, false, running, Some(at()))
        };
        for purpose in ["gate", "main"] {
            assert!(place(purpose, Some(40), 1) < place(purpose, Some(10), 1));
            assert!(place(purpose, Some(10), 1) < place(purpose, None, 1));
        }
        assert!(place("gate", Some(10), 0) < place("gate", Some(40), 1));
    }

    #[test]
    fn a_joined_build_goes_as_a_gate_and_a_release_as_an_artifact() {
        let order = Order::default();
        let place = |purpose, joined| order.place(&of(purpose), joined, 1, None);
        assert_eq!(place("iterate", true), place("gate", false));
        assert_eq!(place("release", false), place("artifact", false));
        assert!(place("ready", true) < place("ready", false));
    }

    #[test]
    fn a_record_without_a_rank_has_it_from_its_purpose_and_start() {
        let mut r = json!({"purpose":"release","started_at":"20261218T163500Z"});
        let old = of_record(&r);
        assert_eq!((old.class.as_str(), old.asked), ("artifact", Some(at())));
        r["rank"] = json!({"class":"ready","priority":true});
        let new = of_record(&r);
        assert_eq!(
            (new.class.as_str(), new.priority, new.asked),
            ("ready", true, None)
        );
    }
}
