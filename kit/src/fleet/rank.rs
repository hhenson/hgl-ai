//! Pure ordering of waiting work for every fleet line (`design/v3/hosts.md`, "Order").

use std::cmp::Ordering;
use std::time::Duration;

use crate::clock::Time;

use super::settings::Hosts;
pub use super::{Asked, Class};

const ALL_CLASSES: [Class; 5] = [
    Class::Gate,
    Class::Ready,
    Class::Iterate,
    Class::Artifact,
    Class::Other,
];

/// Order of a waiting ask: the least starts first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rank {
    Aged(Time),
    Ordinary {
        class: usize,
        ordinary: bool,
        repo_gates: usize,
        asked_at: Time,
    },
}

/// What a waiting line says about one ask's place in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    pub position: usize,
    pub ahead: Vec<(Class, usize)>,
    pub rule: String,
    pub first_at: Option<Time>,
}

/// Rank `a` against the currently `running` asks under live host settings `s` at `now`.
///
/// The least `Rank` starts first:
/// 1. Aged (`now - asked_at >= s.aged()`), oldest `asked_at` first.
/// 2. Class position in `s.order()` (unlisted classes and `Other` come after listed ones).
/// 3. Task priority (`priority == true` before `false`).
/// 4. Among gates, fewer running gates of the same repository on the host.
/// 5. Earliest `asked_at`.
pub fn rank(a: &Asked, running: &[Asked], s: &Hosts, now: Time) -> Rank {
    let repo_gates = if a.class() == Class::Gate {
        running_gates_for(running, a.repo.as_deref())
    } else {
        0
    };
    rank_with_gates(a, repo_gates, s, now)
}

/// Describe `a`'s position in `waiting` given `running` asks, settings `s`, and `now`.
///
/// Equal ranks keep their arrival order in `waiting`. If `a` (matched by `id`) is not in
/// `waiting`, it is placed after any equal-ranked asks already in `waiting`.
pub fn said(a: &Asked, waiting: &[Asked], running: &[Asked], s: &Hosts, now: Time) -> Said {
    let my_rank = rank(a, running, s, now);
    let self_index = waiting.iter().position(|w| w.id == a.id);

    let mut counts = [0usize; 5];
    let mut total_ahead = 0usize;
    for (idx, w) in waiting.iter().enumerate() {
        if self_index == Some(idx) || w.id == a.id {
            continue;
        }
        let w_rank = rank(w, running, s, now);
        let is_ahead = match w_rank.cmp(&my_rank) {
            Ordering::Less => true,
            Ordering::Equal => self_index.is_none_or(|pos| idx < pos),
            Ordering::Greater => false,
        };
        if is_ahead {
            counts[class_slot(w.class())] += 1;
            total_ahead += 1;
        }
    }

    let mut ahead = Vec::new();
    let mut emitted = [false; 5];
    for &c in s.order() {
        let slot = class_slot(c);
        if counts[slot] > 0 && !emitted[slot] {
            ahead.push((c, counts[slot]));
            emitted[slot] = true;
        }
    }
    for c in ALL_CLASSES {
        let slot = class_slot(c);
        if counts[slot] > 0 && !emitted[slot] {
            ahead.push((c, counts[slot]));
            emitted[slot] = true;
        }
    }

    let (rule, first_at) = match my_rank {
        Rank::Aged(_) => {
            let mins = s.aged().as_secs() / 60;
            (format!("waited {mins} min or more, oldest first"), None)
        }
        Rank::Ordinary { repo_gates, .. } => {
            let ask_class = a.class();
            let mut rule = ask_class.as_str().to_owned();
            if a.priority {
                rule.push_str(", priority");
            }
            if ask_class == Class::Gate {
                rule.push_str(&format!(
                    ", fewer running gates first ({repo_gates} in repo), then time asked"
                ));
            }
            (rule, age_deadline(a.asked_at, s.aged()))
        }
    };

    Said {
        position: total_ahead + 1,
        ahead,
        rule,
        first_at,
    }
}

pub(super) fn rank_with_gates(a: &Asked, repo_gates: usize, s: &Hosts, now: Time) -> Rank {
    if has_aged(a.asked_at, s.aged(), now) {
        return Rank::Aged(a.asked_at);
    }
    let ask_class = a.class();
    let class = s
        .order()
        .iter()
        .position(|&c| c == ask_class)
        .unwrap_or(s.order().len());
    Rank::Ordinary {
        class,
        ordinary: !a.priority,
        repo_gates: if ask_class == Class::Gate {
            repo_gates
        } else {
            0
        },
        asked_at: a.asked_at,
    }
}

fn running_gates_for(running: &[Asked], repo: Option<&str>) -> usize {
    let Some(repo) = repo else {
        return 0;
    };
    running
        .iter()
        .filter(|r| r.class() == Class::Gate && r.repo.as_deref() == Some(repo))
        .count()
}

fn has_aged(asked_at: Time, aged: Duration, now: Time) -> bool {
    now.signed_duration_since(asked_at)
        .to_std()
        .is_ok_and(|waited| waited >= aged)
}

fn age_deadline(asked_at: Time, aged: Duration) -> Option<Time> {
    let delta = chrono::TimeDelta::from_std(aged).ok()?;
    asked_at.checked_add_signed(delta)
}

const fn class_slot(c: Class) -> usize {
    match c {
        Class::Gate => 0,
        Class::Ready => 1,
        Class::Iterate => 2,
        Class::Artifact => 3,
        Class::Other => 4,
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use serde_json::json;

    use super::*;
    use crate::clock::parse_stamp;
    use crate::contract::Open;

    fn t(stamp: &str) -> Time {
        parse_stamp(stamp).unwrap()
    }

    fn now() -> Time {
        t("20270101T120000Z")
    }

    fn ask(id: &str, class: Class, priority: bool, repo: Option<&str>, asked_at: Time) -> Asked {
        Asked {
            id: id.into(),
            class: Open::Known(class),
            priority,
            repo: repo.map(str::to_owned),
            asked_at,
        }
    }

    fn ago(id: &str, class: Class, priority: bool, repo: &str, waited_s: i64) -> Asked {
        ask(
            id,
            class,
            priority,
            Some(repo),
            now() - Duration::seconds(waited_s),
        )
    }

    fn hosts(v: serde_json::Value) -> Hosts {
        Hosts::read(&v).unwrap()
    }

    fn sorted_ids<'a>(
        waiting: &'a [Asked],
        running: &[Asked],
        s: &Hosts,
        at: Time,
    ) -> Vec<&'a str> {
        let mut line: Vec<&Asked> = waiting.iter().collect();
        line.sort_by_key(|a| rank(a, running, s, at));
        line.into_iter().map(|a| a.id.as_str()).collect()
    }

    /// Restates `units/builder/src/service/queue.rs:24`:
    /// `later_gates_from_another_repo_take_turns_at_two_places`.
    #[test]
    fn table_later_gates_from_another_repo_take_turns_at_two_places() {
        let now = t("20261218T163500Z");
        let a_gate = |n: i64| {
            ask(
                &format!("a-{n}"),
                Class::Gate,
                false,
                Some("a"),
                now - Duration::seconds(100 - n),
            )
        };
        let b_gate = |n: i64| {
            ask(
                &format!("b-{n}"),
                Class::Gate,
                false,
                Some("b"),
                now - Duration::seconds(50 - n),
            )
        };

        let cases = [
            ("default hosts", Hosts::default(), 1usize),
            ("present hosts", hosts(json!({"hosts": {}})), 1),
            ("empty order", hosts(json!({"hosts": {"order": []}})), 2),
        ];

        for (label, s, later) in cases {
            let mut running = vec![a_gate(1), a_gate(2)];
            let mut waiting: Vec<Asked> = (3..=6).map(a_gate).collect();
            for n in 1..=later as i64 {
                waiting.push(b_gate(n));
            }

            // One `a` gate ends: 1 running in `a`, 0 in `b`. `b-1` jumps to position 1.
            running.remove(0);
            let b1 = waiting.iter().find(|w| w.id == "b-1").unwrap();
            let a3 = waiting.iter().find(|w| w.id == "a-3").unwrap();

            let b1_said = said(b1, &waiting, &running, &s, now);
            assert_eq!(b1_said.position, 1, "{label}");
            assert!(b1_said.ahead.is_empty(), "{label}");
            assert!(
                b1_said
                    .rule
                    .contains("fewer running gates first (0 in repo)"),
                "{label}: {}",
                b1_said.rule
            );

            let a3_said = said(a3, &waiting, &running, &s, now);
            assert_eq!(a3_said.position, later + 1, "{label}");
            assert_eq!(a3_said.ahead, [(Class::Gate, later)], "{label}");
            assert!(
                a3_said
                    .rule
                    .contains("fewer running gates first (1 in repo)"),
                "{label}: {}",
                a3_said.rule
            );

            // `b-1` starts. Then the second `a` gate ends: 0 running in `a`, 1 in `b`.
            let next = sorted_ids(&waiting, &running, &s, now)[0].to_owned();
            assert_eq!(next, "b-1", "{label}");
            let b1_taken = waiting.remove(waiting.iter().position(|w| w.id == "b-1").unwrap());
            running.push(b1_taken);
            running.remove(0); // `a-2` ends

            // Now `a-3` goes first (0 running in `a` vs 1 in `b`).
            assert_eq!(sorted_ids(&waiting, &running, &s, now)[0], "a-3", "{label}");
            let a3_taken = waiting.remove(waiting.iter().position(|w| w.id == "a-3").unwrap());
            running.push(a3_taken);
            running.remove(0); // `b-1` ends: 1 running in `a`, 0 in `b`

            let expected_after = if later == 2 { "b-2" } else { "a-4" };
            assert_eq!(
                sorted_ids(&waiting, &running, &s, now)[0],
                expected_after,
                "{label}"
            );
        }
    }

    /// Restates `units/builder/src/service/queue.rs:65`:
    /// `the_earlier_ask_goes_first_whatever_came_first`.
    #[test]
    fn table_earlier_ask_goes_first_regardless_of_arrival_order() {
        let at = t("20261218T163600Z");
        let newer_t = t("20261218T163530Z");
        let older_t = t("20261218T163500Z");

        let cases = [
            ("gate", Class::Gate, true),
            ("ready", Class::Ready, false),
            ("iterate", Class::Iterate, false),
            ("artifact", Class::Artifact, false),
            ("other", Class::Other, false),
        ];

        for (label, class, expects_time_asked_suffix) in cases {
            let s = Hosts::default();
            let waiting = vec![
                ask("later", class, false, Some("demo"), newer_t),
                ask("earlier", class, false, Some("demo"), older_t),
            ];
            assert_eq!(
                sorted_ids(&waiting, &[], &s, at),
                ["earlier", "later"],
                "{label}"
            );

            let earlier_said = said(&waiting[1], &waiting, &[], &s, at);
            let later_said = said(&waiting[0], &waiting, &[], &s, at);
            assert_eq!(earlier_said.position, 1, "{label}");
            assert_eq!(later_said.position, 2, "{label}");
            assert_eq!(later_said.ahead, [(class, 1)], "{label}");
            assert_eq!(
                earlier_said.rule.ends_with(", then time asked"),
                expects_time_asked_suffix,
                "{label}: {}",
                earlier_said.rule
            );
        }
    }

    /// Restates `units/builder/src/service/queue.rs:88` (`main_waits_behind_later_ready_and_gate`)
    /// and custom class ordering (`queue.rs:138`).
    #[test]
    fn table_class_order_defaults_and_overrides() {
        let s_absent = Hosts::default();
        let s_present = hosts(json!({"hosts": {}}));
        let s_iterate_first = hosts(json!({
            "hosts": {"order": ["iterate", "ready", "artifact", "gate"]}
        }));
        let s_partial = hosts(json!({
            "hosts": {"order": ["ready", "gate"]}
        }));

        let line = vec![
            ago("other", Class::Other, false, "demo", 50),
            ago("iterate", Class::Iterate, false, "demo", 40),
            ago("artifact", Class::Artifact, false, "demo", 30),
            ago("ready", Class::Ready, false, "demo", 20),
            ago("gate", Class::Gate, false, "demo", 10),
        ];

        let cases: &[(&str, &Hosts, &[&str])] = &[
            (
                "absent hosts: today's order (gate, ready, artifact, iterate, other)",
                &s_absent,
                &["gate", "ready", "artifact", "iterate", "other"],
            ),
            (
                "present hosts: new order (gate, ready, iterate, artifact, other)",
                &s_present,
                &["gate", "ready", "iterate", "artifact", "other"],
            ),
            (
                "custom order: iterate first",
                &s_iterate_first,
                &["iterate", "ready", "artifact", "gate", "other"],
            ),
            (
                "partial order: unlisted classes follow in asked_at order",
                &s_partial,
                &["ready", "gate", "other", "iterate", "artifact"],
            ),
        ];

        for (label, s, expected) in cases {
            assert_eq!(sorted_ids(&line, &[], s, now()), *expected, "{label}");
        }
    }

    /// Restates the policy order tests (`units/builder/src/service/queue/policy.rs:158` /
    /// `units/builder/src/rank.rs` / `kit/src/rank.rs`): age boundary, class, priority,
    /// running gates, asked_at, and unknown wire classes.
    #[test]
    fn table_five_rule_hierarchy_and_age_boundaries() {
        let s_absent = Hosts::default(); // 60 min
        let s_present = hosts(json!({"hosts": {}})); // 20 min
        let s_custom = hosts(json!({"hosts": {"aged_minutes": 5}}));

        // 1. Age goes before class, priority and running gates; oldest first.
        let running = vec![ago("r1", Class::Gate, false, "busy", 10)];
        let line = vec![
            ago("fresh-gate-prio", Class::Gate, true, "idle", 0),
            ago("aged-iterate", Class::Iterate, false, "busy", 3600),
            ago("aged-ready-prio", Class::Ready, true, "idle", 3601),
            ago("aged-other-oldest", Class::Other, false, "busy", 7200),
        ];
        assert_eq!(
            sorted_ids(&line, &running, &s_absent, now()),
            [
                "aged-other-oldest",
                "aged-ready-prio",
                "aged-iterate",
                "fresh-gate-prio"
            ]
        );

        // 2. Exact age threshold boundary for absent (60m), present (20m) and custom (5m).
        for (label, s, mins) in [
            ("absent 60m", &s_absent, 60i64),
            ("present 20m", &s_present, 20),
            ("custom 5m", &s_custom, 5),
        ] {
            let fresh_gate = ago("gate", Class::Gate, true, "demo", 0);
            let at_limit = ago("at-limit", Class::Iterate, false, "demo", mins * 60);
            let mut just_short = at_limit.clone();
            just_short.id = "just-short".into();
            just_short.asked_at += Duration::nanoseconds(1);

            assert!(
                rank(&at_limit, &[], s, now()) < rank(&fresh_gate, &[], s, now()),
                "{label}: at limit must be aged"
            );
            assert!(
                rank(&just_short, &[], s, now()) > rank(&fresh_gate, &[], s, now()),
                "{label}: 1ns short must not be aged"
            );

            let aged_said = said(
                &at_limit,
                &[fresh_gate.clone(), at_limit.clone()],
                &[],
                s,
                now(),
            );
            assert_eq!(aged_said.position, 1, "{label}");
            assert_eq!(aged_said.first_at, None, "{label}");
            assert_eq!(
                aged_said.rule,
                format!("waited {mins} min or more, oldest first"),
                "{label}"
            );

            let short_said = said(
                &just_short,
                &[fresh_gate, just_short.clone()],
                &[],
                s,
                now(),
            );
            assert_eq!(short_said.position, 2, "{label}");
            assert_eq!(
                short_said.first_at,
                Some(just_short.asked_at + Duration::minutes(mins)),
                "{label}"
            );
            assert_eq!(short_said.rule, "iterate", "{label}");
        }

        // 3. Class before priority; priority before fewer running gates; running gates before asked_at.
        let running = vec![
            ago("g-b1", Class::Gate, false, "busy", 5),
            ago("g-b2", Class::Gate, false, "busy", 4),
            ago("g-l1", Class::Gate, false, "light", 3),
            // Running non-gates do not count as running gates.
            ago("r-i1", Class::Ready, false, "idle", 2),
        ];
        let line = vec![
            ago("ready-prio", Class::Ready, true, "idle", 500),
            ago("gate-busy", Class::Gate, false, "busy", 500),
            ago("gate-light-later", Class::Gate, false, "light", 10),
            ago("gate-light-earlier", Class::Gate, false, "light", 40),
            ago("gate-idle", Class::Gate, false, "idle", 0),
            ago("gate-busy-prio", Class::Gate, true, "busy", 0),
        ];
        assert_eq!(
            sorted_ids(&line, &running, &s_present, now()),
            [
                "gate-busy-prio",
                "gate-idle",
                "gate-light-earlier",
                "gate-light-later",
                "gate-busy",
                "ready-prio",
            ]
        );
    }

    #[test]
    fn said_reports_class_breakdown_arrival_ties_and_unknown_classes() {
        let s = hosts(json!({"hosts": {}}));
        let same_t = now() - Duration::seconds(10);
        let unknown = Asked {
            id: "unknown".into(),
            class: Open::Other("later-class".into()),
            priority: false,
            repo: None,
            asked_at: same_t,
        };
        let waiting = vec![
            ask("g1", Class::Gate, false, Some("demo"), same_t),
            ask("r1", Class::Ready, true, Some("demo"), same_t),
            ask("r2", Class::Ready, false, Some("demo"), same_t),
            ask("r3", Class::Ready, false, Some("demo"), same_t),
            unknown.clone(),
        ];

        // Ties in `waiting` keep arrival order: r2 is before r3.
        let r2_said = said(&waiting[2], &waiting, &[], &s, now());
        assert_eq!(r2_said.position, 3);
        assert_eq!(r2_said.ahead, [(Class::Gate, 1), (Class::Ready, 1)]);
        assert_eq!(r2_said.rule, "ready");

        let r3_said = said(&waiting[3], &waiting, &[], &s, now());
        assert_eq!(r3_said.position, 4);
        assert_eq!(r3_said.ahead, [(Class::Gate, 1), (Class::Ready, 2)]);

        // An ask not yet in `waiting` goes behind equal-ranked asks already waiting.
        let newcomer = ask("r4", Class::Ready, false, Some("demo"), same_t);
        let newcomer_said = said(&newcomer, &waiting, &[], &s, now());
        assert_eq!(newcomer_said.position, 5);
        assert_eq!(newcomer_said.ahead, [(Class::Gate, 1), (Class::Ready, 3)]);

        // Priority rule formatting and unknown wire class as `other`.
        let r1_said = said(&waiting[1], &waiting, &[], &s, now());
        assert_eq!(r1_said.rule, "ready, priority");
        let unknown_said = said(&unknown, &waiting, &[], &s, now());
        assert_eq!(unknown_said.position, 5);
        assert_eq!(unknown_said.rule, "other");
        assert_eq!(unknown_said.ahead, [(Class::Gate, 1), (Class::Ready, 3)]);

        // Gates with `repo: None` count 0 running gates and do not match other `repo: None` gates.
        let running_no_repo = vec![ask("rg", Class::Gate, false, None, same_t)];
        let gate_no_repo = ask("wg", Class::Gate, false, None, same_t);
        assert_eq!(
            rank(&gate_no_repo, &running_no_repo, &s, now()),
            Rank::Ordinary {
                class: 0,
                ordinary: true,
                repo_gates: 0,
                asked_at: same_t,
            }
        );
    }
}
