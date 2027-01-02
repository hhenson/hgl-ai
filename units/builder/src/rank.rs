//! Build-record ranks and their conversion to the fleet's pure queue ordering.
use hgl_ai_kit::{
    clock::Time,
    contract::Open,
    fleet::{self, Asked, Class, Hosts},
    rank::{Key, Rank, Setting, key},
};
use serde_json::{Value, json};

const CLASSES: [&str; 4] = ["gate", "ready", "artifact", "iterate"];
const GATE: &str = CLASSES[0];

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

/// Count the record `r` as asked `at`, by the hub's clock, also where that is ahead of this
/// host's. The time in an envelope is its sender's, and orders nothing.
pub(crate) fn ask_at(r: &mut Value, at: Time) {
    let mut rank = of_record(r);
    rank.asked = Some(at);
    r["rank"] = serde_json::json!(rank);
}

pub(crate) fn is_main(rank: &Rank) -> bool {
    rank.class == "main"
}

pub(crate) fn is_gate(rank: &Rank) -> bool {
    rank.class == GATE
}

/// One build or running ask in the form the fleet's pure ranking functions take. A missing
/// time sorts last among equals and never ages, as the old optional build-record time did.
pub(crate) fn asked(id: impl Into<String>, rank: &Rank, repo: &str, joined: bool) -> Asked {
    let class = class_of(rank, joined);
    Asked {
        id: id.into(),
        class: Open::Known(class),
        priority: rank.priority && !is_main(rank),
        repo: Some(repo.to_owned()),
        asked_at: rank.asked.unwrap_or(Time::MAX_UTC),
    }
}

/// The class shared by queue ranking and the published offer line.
pub(crate) fn class_of(rank: &Rank, joined: bool) -> Class {
    if is_main(rank) {
        return Class::Other;
    }
    if joined || is_gate(rank) {
        return Class::Gate;
    }
    match rank.class.as_str() {
        "ready" => Class::Ready,
        "iterate" => Class::Iterate,
        "artifact" | "release" => Class::Artifact,
        _ => Class::Other,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PlaceKey {
    Fleet(fleet::Rank),
    Legacy(Key),
}

/// A fixed main still goes after foreground builds and never ages.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Place {
    main: bool,
    key: PlaceKey,
}

/// `hosts` of the whole rules document. While that section is absent, the builder's former
/// `queue_order.<host>` still selects the classes and the former defaults stay in force.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Order {
    hosts: Hosts,
    gates_only: bool,
    aged_zero: bool,
}

impl std::ops::Deref for Order {
    type Target = Hosts;

    fn deref(&self) -> &Self::Target {
        &self.hosts
    }
}

impl Order {
    #[cfg(test)]
    pub fn read(section: &Value, host: &str) -> Result<Self, String> {
        Self::read_rules(&Value::Null, section, host)
    }

    pub fn read_rules(rules: &Value, section: &Value, host: &str) -> Result<Self, String> {
        if rules.get("hosts").is_some() {
            return Hosts::read(rules).map(|hosts| Self {
                hosts,
                gates_only: false,
                aged_zero: false,
            });
        }
        let mut effective = json!({"hosts": {
            "order": CLASSES,
            "aged_minutes": 60,
        }});
        let mut gates_only = false;
        if let Some(hosts) = section.get("queue_order") {
            let hosts = hosts
                .as_object()
                .ok_or_else(|| "queue_order needs a table by host".to_owned())?;
            if let Some(value) = hosts.get(host) {
                let order: Vec<String> = serde_json::from_value(value.clone())
                    .map_err(|e| format!("queue_order: {e}"))?;
                let whole = order.len() == CLASSES.len()
                    && CLASSES.iter().all(|c| order.iter().any(|o| o == c));
                if !order.is_empty() && !whole {
                    return Err(
                        "queue_order needs gate, ready, artifact and iterate once each, or []"
                            .into(),
                    );
                }
                gates_only = order.is_empty();
                effective["hosts"]["order"] = json!(order);
            }
        }
        if let Some(hosts) = section.get("queue_wait_minutes") {
            let hosts = hosts
                .as_object()
                .ok_or_else(|| "queue_wait_minutes needs a table by host".to_owned())?;
            if let Some(value) = hosts.get(host) {
                let minutes: u32 = serde_json::from_value(value.clone())
                    .map_err(|e| format!("queue_wait_minutes: {e}"))?;
                effective["hosts"]["aged_minutes"] = json!(minutes.max(1));
            }
        }
        let aged_zero = section
            .get("queue_wait_minutes")
            .and_then(|hosts| hosts.get(host))
            .is_some_and(|minutes| minutes == 0);
        let hosts = Hosts::read(&effective)?;
        Ok(Self {
            hosts,
            gates_only,
            aged_zero,
        })
    }

    pub fn gates_only(&self) -> bool {
        self.gates_only
    }

    fn rank_time(&self, now: Option<Time>) -> Time {
        if self.aged_zero {
            Time::MAX_UTC
        } else {
            now.unwrap_or(Time::MIN_UTC)
        }
    }

    pub fn said(&self, a: &Asked, waiting: &[Asked], running: &[Asked], now: Time) -> fleet::Said {
        let mut said =
            fleet::rank::said(a, waiting, running, &self.hosts, self.rank_time(Some(now)));
        let aged = matches!(
            fleet::rank::rank(a, running, &self.hosts, self.rank_time(Some(now))),
            fleet::Rank::Aged(_)
        );
        if self.aged_zero {
            if aged {
                said.rule = "waited 0 min or more, oldest first".into();
            }
            said.first_at = None;
        }
        said
    }

    pub fn place(
        &self,
        id: impl Into<String>,
        rank: &Rank,
        repo: &str,
        joined: bool,
        running: &[Asked],
        now: Option<Time>,
    ) -> Place {
        let main = is_main(rank);
        let gate = !main && (joined || is_gate(rank));
        if self.gates_only {
            let rank = Rank {
                class: if gate { GATE } else { &rank.class }.into(),
                priority: rank.priority && !main,
                asked: rank.asked,
            };
            let running = running
                .iter()
                .filter(|a| a.class() == Class::Gate && a.repo.as_deref() == Some(repo))
                .count();
            let setting = Setting {
                order: Vec::new(),
                wait_minutes: 0,
            };
            return Place {
                main,
                key: PlaceKey::Legacy(key(&rank, &setting, Time::MIN_UTC, gate.then_some(running))),
            };
        }
        let asked = asked(id, rank, repo, gate);
        let now = self.rank_time(now.filter(|_| !main));
        Place {
            main,
            key: PlaceKey::Fleet(fleet::rank::rank(&asked, running, &self.hosts, now)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at() -> Time {
        crate::parse_stamp("20261218T163500Z").unwrap()
    }

    #[test]
    fn hosts_override_the_legacy_order_and_the_absent_section_keeps_its_fallback() {
        let legacy = json!({"queue_order":{"a":["iterate","ready","artifact","gate"]}});
        let order = Order::read(&legacy, "a").unwrap();
        assert_eq!(order.order()[0], Class::Iterate);
        assert_eq!(order.aged(), std::time::Duration::from_secs(60 * 60));

        let present = json!({"hosts":{}});
        let order = Order::read_rules(&present, &legacy, "a").unwrap();
        assert_eq!(
            order.order(),
            &[Class::Gate, Class::Ready, Class::Iterate, Class::Artifact]
        );
        assert_eq!(order.aged(), std::time::Duration::from_secs(20 * 60));
        assert!(!order.aged_zero);
    }

    #[test]
    fn the_legacy_order_keeps_its_validation() {
        for bad in [
            json!({"queue_order": 1}),
            json!({"queue_order": {"a": 1}}),
            json!({"queue_order": {"a": ["gate"]}}),
            json!({"queue_order": {"a": ["gate","gate","ready","artifact"]}}),
        ] {
            assert!(Order::read(&bad, "a").is_err(), "{bad}");
        }
        let empty = Order::read(&json!({"queue_order":{"a":[]}}), "a").unwrap();
        assert!(empty.order().is_empty() && empty.gates_only());
    }

    #[test]
    fn legacy_wait_minutes_are_per_host_and_zero_ages_immediately() {
        let section = json!({"queue_wait_minutes":{"a":0,"b":5}});
        let zero = Order::read(&section, "a").unwrap();
        assert!(zero.aged_zero);
        let five = Order::read(&section, "b").unwrap();
        assert_eq!(five.aged(), std::time::Duration::from_secs(5 * 60));
        assert!(!five.aged_zero);
        assert_eq!(
            Order::read(&section, "c").unwrap().aged(),
            std::time::Duration::from_secs(60 * 60)
        );

        let rank = Rank {
            asked: Some(at() - chrono::Duration::days(1)),
            ..of("ready")
        };
        let asked = asked("old", &rank, "demo", false);
        let said = zero.said(&asked, std::slice::from_ref(&asked), &[], at());
        assert_eq!(said.first_at, None);
        assert_eq!(said.rule, "waited 0 min or more, oldest first");

        let timeless = super::asked("timeless", &of("ready"), "demo", false);
        let said = zero.said(&timeless, std::slice::from_ref(&timeless), &[], at());
        assert_eq!(said.first_at, None);
        assert_eq!(said.rule, "ready");

        for bad in [
            json!({"queue_wait_minutes": 1}),
            json!({"queue_wait_minutes": {"a": -1}}),
            json!({"queue_wait_minutes": {"a": "5"}}),
        ] {
            assert!(Order::read(&bad, "a").is_err(), "{bad}");
        }
    }

    #[test]
    fn fixed_main_never_uses_task_priority() {
        let rank = Rank {
            priority: true,
            ..of("main")
        };
        assert!(!asked("main", &rank, "demo", false).priority);
    }

    #[test]
    fn a_build_without_a_time_or_clock_does_not_age() {
        let order = Order::default();
        let main = order.place("main", &of("main"), "demo", false, &[], Some(at()));
        let fresh = order.place(
            "fresh",
            &Rank {
                asked: Some(at()),
                ..of("custom")
            },
            "demo",
            false,
            &[],
            Some(at()),
        );
        assert!(fresh < main);

        let old = of("main");
        let old = order.place(
            "main",
            &Rank {
                asked: Some(at() - chrono::Duration::days(1)),
                ..old
            },
            "demo",
            false,
            &[],
            Some(at()),
        );
        assert!(fresh < old);
    }

    #[test]
    fn the_time_asked_orders_equals_after_the_running_gates() {
        let order = Order::default();
        let place = |purpose, seconds: Option<i64>, running: Vec<Asked>| {
            let rank = Rank {
                asked: seconds.map(|s| at() - chrono::Duration::seconds(s)),
                ..of(purpose)
            };
            order.place("next", &rank, "demo", false, &running, Some(at()))
        };
        for purpose in ["gate", "main"] {
            assert!(place(purpose, Some(40), vec![]) < place(purpose, Some(10), vec![]));
            assert!(place(purpose, Some(10), vec![]) < place(purpose, None, vec![]));
        }
        let running = |repo| asked("running", &of("gate"), repo, false);
        assert!(place("gate", Some(10), vec![]) < place("gate", Some(40), vec![running("demo")]));
    }

    #[test]
    fn a_joined_build_goes_as_a_gate_and_a_release_as_an_artifact() {
        let joined = asked("joined", &of("iterate"), "demo", true);
        let gate = asked("gate", &of("gate"), "demo", false);
        assert_eq!(joined.class(), Class::Gate);
        assert_eq!(gate.class(), Class::Gate);
        assert_eq!(
            asked("release", &of("release"), "demo", false).class(),
            Class::Artifact
        );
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
