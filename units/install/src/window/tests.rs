//! The forge and both stacks, played. Every step looks who can land.
use super::*;
use crate::access::window::Mark;

/// The shared repository. `late` is a push of v3 that is still on its way, with the mark
/// that it names.
struct World {
    rule: Value,
    main: String,
    mark: String,
    late: Option<String>,
    v2: Halt,
    v3: Lander,
    record: Record,
}

fn rules() -> Rules {
    Rules {
        v2: Side {
            principal: "v2-bot".into(),
            statuses: vec!["gate".into()],
            status_writer: "v2-gate".into(),
        },
        v3: Side {
            principal: "v3-lander".into(),
            ..Side::default()
        },
        keep: vec!["owner".into()],
    }
}

fn on() -> Halt {
    Halt {
        on: true,
        act: vec!["v2: switch it off".into()],
        unknown: vec![],
    }
}

impl World {
    /// v3 has the window and serves the repository. v2 is off.
    fn new() -> Self {
        let rule = json!({
            "enable_push": true, "enable_push_whitelist": true,
            "push_whitelist_usernames": ["owner", "v3-lander"],
            "push_whitelist_teams": null, "push_whitelist_deploy_keys": false,
            "enable_merge_whitelist": true, "merge_whitelist_usernames": ["owner"],
            "merge_whitelist_teams": [], "apply_to_admins": true,
            "enable_status_check": true, "status_check_contexts": ["license"],
            "required_approvals": 2, "require_signed_commits": true,
        });
        Self {
            rule,
            main: "c1".into(),
            mark: "m1".into(),
            late: None,
            v2: Halt::default(),
            v3: Lander {
                running: true,
                ..Lander::default()
            },
            record: Record::new("o/one"),
        }
    }

    fn enabled(&self) -> Vec<Holder> {
        let rules = rules();
        let on = [(V2, self.v2.on), (V3, !self.v3.followed)];
        let on = on.into_iter().filter(|(_, on)| *on);
        let may = on.filter(|(stack, _)| rules.may(*stack, &self.rule));
        may.map(|(stack, _)| stack).collect()
    }

    fn judge(&mut self, to: Holder) -> Verdict {
        let forge = Seen {
            rule: self.rule.clone(),
            main: self.main.clone(),
            mark: Some(Mark {
                at: self.mark.clone(),
                lands: false,
            }),
            may_write: true,
            statuses: [("gate".to_owned(), "v2-gate".to_owned())].into(),
        };
        let look = Look {
            forge: &forge,
            guarded: true,
            v2: &self.v2,
            v3: &self.v3,
        };
        self.record.judge(&rules(), &look, to, 7)
    }

    /// The forge stores the rule. The record went through its file before that.
    fn store(&mut self, holder: Holder) {
        // Nothing can land at a write, whichever way it ends.
        assert!(self.enabled().is_empty());
        for (key, value) in rules().fields(holder, &self.rule).as_object().unwrap() {
            self.rule[key] = value.clone();
        }
        assert!(self.enabled().len() < 2);
        self.restart();
    }

    fn restart(&mut self) {
        let text = serde_json::to_string(&self.record).unwrap();
        self.record = serde_json::from_str(&text).unwrap();
    }

    /// Run until nothing more can be written: the writes, and the last verdict.
    fn run(&mut self, to: Holder) -> (Vec<Holder>, Verdict) {
        let mut writes = vec![];
        loop {
            let verdict = self.judge(to);
            let Next::Write(holder) = verdict.next else {
                return (writes, verdict);
            };
            assert!(verdict.act.is_empty() && verdict.unknown.is_empty());
            self.store(holder);
            writes.push(holder);
            assert!(writes.len() < 4, "no end: {writes:?}");
        }
    }

    /// The late push arrives. The forge takes it where the pusher has the right and the mark
    /// is the one that it names.
    fn arrives(&mut self) -> bool {
        let mark = self.late.take().unwrap();
        let taken = rules().may(V3, &self.rule) && self.mark == mark;
        if taken {
            (self.main, self.mark) = ("late".into(), "late-mark".into());
        }
        taken
    }

    /// v3's lander has nothing left, the command has seen it, and the repository is followed.
    fn stop_v3(&mut self) {
        let verdict = self.judge(V2);
        assert_eq!(verdict.next, Next::Wait);
        assert!(verdict.act[0].contains("nothing left to settle"));
        self.v3.followed = true;
    }
}

fn says(verdict: &Verdict, why: &str) {
    assert_eq!(verdict.next, Next::Wait, "{why}");
    let mut all = verdict.act.iter().chain(&verdict.unknown);
    assert!(
        all.any(|line| line.contains(why)),
        "{why}: {:?} {:?}",
        verdict.act,
        verdict.unknown
    );
}

#[test]
fn a_fix_of_v2_gets_the_window_and_v3_gets_it_back() {
    let mut w = World::new();
    assert_eq!(w.enabled(), [V3]);
    w.stop_v3();
    let (writes, verdict) = w.run(V2);
    // Nobody first, then v2. The approvals, the signing and another's status stay.
    assert_eq!(writes, [Holder::None, V2]);
    assert_eq!(verdict.next, Next::Done);
    for (key, now) in [
        (PUSH, json!(["owner", "v2-bot"])),
        (MERGE, json!(["owner", "v2-bot"])),
        (CONTEXTS, json!(["license", "gate"])),
        ("required_approvals", json!(2)),
        ("require_signed_commits", json!(true)),
    ] {
        assert_eq!(w.rule[key], now, "{key}");
    }
    assert!(!w.record.leaves_v3());

    // v2 lands its fix. That is its own window's, and no landing of v3.
    w.v2 = on();
    assert_eq!(w.enabled(), [V2]);
    w.main = "c2".into();
    let (writes, verdict) = w.run(V2);
    assert!(writes.is_empty() && verdict.next == Next::Done);
    assert_eq!(
        verdict.notes,
        ["main went from c1 to c2 in the window of v2"]
    );
    assert_eq!(w.record.settled.as_deref(), Some("m1"));

    says(&w.judge(V3), "v2: switch it off");
    w.v2 = Halt::default();
    let (writes, verdict) = w.run(V3);
    assert_eq!(writes, [Holder::None, V3]);
    assert_eq!(verdict.next, Next::Done);
    assert_eq!(w.rule[PUSH], json!(["owner", "v3-lander"]));
    assert_eq!(w.rule[MERGE], json!(["owner"]));
    assert_eq!(w.rule[CONTEXTS], json!(["license"]));
    w.v3.followed = false;
    assert_eq!(w.enabled(), [V3]);
    assert_eq!(w.judge(V3).next, Next::Done);
    let holders: Vec<_> = w.record.windows.iter().map(|w| w.holder).collect();
    assert_eq!(holders, [V2, V3]);
    assert!(w.record.leaves_v3());
}

#[test]
fn a_pending_recovery_or_an_open_ask_keeps_v3s_window() {
    let mut w = World::new();
    w.v3.asks = 1;
    says(&w.judge(V2), "1 open land asks");
    // The rules can say `followed` too early: then the lander settles nothing any more.
    w.v3.asks = 0;
    w.v3.trouble = Some("an earlier attempt is not settled".into());
    says(&w.judge(V2), "an earlier attempt is not settled");
    w.v3.followed = true;
    w.v3.trouble = None;
    says(&w.judge(V2), "Take `followed` out");
    w.v3.followed = false;
    w.stop_v3();
    assert_eq!(w.run(V2).1.next, Next::Done);
}

#[test]
fn an_uncertain_push_needs_a_mark_that_moved_before_main_counts() {
    let mut w = World::new();
    w.v3.asks = 1;
    w.v3.under_way = true;
    w.late = Some("m1".into());
    says(&w.judge(V2), "has no known end");
    w.restart();
    // An empty queue at the same mark shows nothing of that push.
    w.v3.asks = 0;
    w.v3.under_way = false;
    says(&w.judge(V2), "has no known end");
    w.v3.followed = true;
    says(&w.judge(V2), "has no known end");
    w.v3.followed = false;
    // The lander moves its mark. The push can come now, and changes nothing.
    w.mark = "m2".into();
    w.stop_v3();
    assert!(!w.arrives());
    assert_eq!(w.run(V2).1.next, Next::Done);
    assert_eq!(w.main, "c1");
}

#[test]
fn a_push_after_the_last_look_at_the_lander_takes_its_word_back() {
    let mut w = World::new();
    w.stop_v3();
    // One that had begun before `followed` was there.
    w.late = Some("m1".into());
    assert!(w.arrives());
    says(&w.judge(V2), "at this mark. Take `followed` out");
    w.v3.followed = false;
    w.stop_v3();
    assert_eq!(w.run(V2).1.next, Next::Done);
}

#[test]
fn a_late_push_finds_no_right_in_the_window_of_v2() {
    let mut w = World::new();
    w.stop_v3();
    w.late = Some("m1".into());
    assert_eq!(w.run(V2).1.next, Next::Done);
    assert!(!w.arrives());
}

#[test]
fn main_that_moved_after_both_were_stopped_is_looked_at_once() {
    let mut w = World::new();
    w.stop_v3();
    assert_eq!(w.judge(V2).next, Next::Write(Holder::None));
    // The forge had taken it before the right went.
    (w.main, w.mark) = ("c9".into(), "m9".into());
    w.store(Holder::None);
    says(&w.judge(V2), "main was c1 and is c9");
    w.restart();
    assert_eq!(w.run(V2).0, [V2]);
    assert_eq!(w.record.main.as_deref(), Some("c9"));
}

#[test]
fn a_run_that_ends_at_any_write_is_finished_by_the_next() {
    // Whether the write came through before the run ended, or did not.
    for stored in [[false, false], [false, true], [true, false], [true, true]] {
        let mut w = World::new();
        w.stop_v3();
        for (stored, holder) in stored.into_iter().zip([Holder::None, V2]) {
            assert_eq!(w.judge(V2).next, Next::Write(holder));
            // No repair may give v3 the right back from here on.
            assert!(!w.record.leaves_v3());
            if !stored {
                w.restart();
                assert_eq!(w.judge(V2).next, Next::Write(holder));
            }
            w.store(holder);
        }
        assert_eq!(w.judge(V2).next, Next::Done);
        assert_eq!(w.rule[PUSH], json!(["owner", "v2-bot"]));
        assert_eq!(w.record.intent, None);
    }
}

#[test]
fn a_turn_can_change_its_mind_between_the_writes() {
    let mut w = World::new();
    w.stop_v3();
    assert_eq!(w.judge(V2).next, Next::Write(Holder::None));
    w.store(Holder::None);
    let (writes, verdict) = w.run(V3);
    assert_eq!((writes, verdict.next), (vec![V3], Next::Done));
    let (writes, verdict) = w.run(Holder::None);
    assert_eq!((writes, verdict.next), (vec![Holder::None], Next::Done));
    assert_eq!(w.rule[PUSH], json!(["owner"]));
}

#[test]
fn a_stale_repair_that_lets_both_push_is_named_and_undone() {
    let mut w = World::new();
    // v2's schedule put its lander back, from the settings before.
    w.rule[PUSH] = json!(["v2-bot", "v3-lander"]);
    w.v2 = on();
    let verdict = w.judge(V3);
    says(&verdict, "BOTH STACKS CAN LAND NOW");
    says(&verdict, "v2: switch it off");
    assert_eq!(verdict.enabled, [V2, V3]);
    // Off, but its repair by schedule is not.
    w.v2 = Halt {
        on: false,
        act: vec!["v2: stop and disable repair.timer".into()],
        unknown: vec![],
    };
    says(&w.judge(V3), "repair.timer");
    w.v2 = Halt::default();
    says(&w.judge(V3), "Set `followed = true`");
    w.v3.followed = true;
    let (writes, verdict) = w.run(V3);
    assert_eq!((writes, verdict.next), (vec![Holder::None, V3], Next::Done));
    assert_eq!(w.rule[PUSH], json!(["v3-lander"]));
}

#[test]
fn neither_gets_the_window_from_what_is_not_known() {
    for right in [json!([]), json!(["v2-bot", "v3-lander"])] {
        for to in [V2, V3] {
            let mut w = World::new();
            w.rule[PUSH] = right.clone();
            w.v3.unknown = Some("the hub does not answer".into());
            says(&w.judge(to), "the hub does not answer");
            w.v3.unknown = None;
            w.v2.unknown = vec!["v2: no whole answer".into()];
            says(&w.judge(to), "no whole answer");
        }
    }
    let mut w = World::new();
    w.v3.running = false;
    says(&w.judge(V2), "does not run, so it cannot say");
    assert_eq!(w.record.settled, None);
}

#[test]
fn a_grant_by_another_way_than_a_known_user_stops_every_write() {
    for (key, value, why) in [
        (PUSH, json!(["v3-lander", "stranger"]), "names stranger"),
        (MERGE, json!(["stranger"]), "names stranger"),
        ("push_whitelist_teams", json!(["bots"]), "teams: bots"),
        ("merge_whitelist_teams", json!(["bots"]), "teams: bots"),
        ("push_whitelist_deploy_keys", json!(true), "deploy keys"),
        ("enable_push_whitelist", json!(false), "whoever may write"),
        ("enable_merge_whitelist", Value::Null, "whoever may write"),
        ("apply_to_admins", json!(false), "administrators"),
    ] {
        let mut w = World::new();
        w.stop_v3();
        w.rule[key] = value;
        says(&w.judge(V2), why);
    }
}

#[test]
fn v3_gets_no_window_without_its_mark_and_a_status_needs_its_writer() {
    let seen = |w: &World, by: &str| Seen {
        rule: w.rule.clone(),
        main: "c1".into(),
        mark: None,
        may_write: false,
        statuses: [("gate".to_owned(), by.to_owned())].into(),
    };
    let mut w = World::new();
    let forge = seen(&w, "stranger");
    let look = Look {
        forge: &forge,
        guarded: false,
        v2: &w.v2,
        v3: &w.v3,
    };
    let verdict = w.record.judge(&rules(), &look, V3, 7);
    says(&verdict, "could move v3's mark");
    says(&verdict, "may not write in the repository");
    let verdict = w.record.judge(&rules(), &look, V2, 7);
    says(&verdict, "is by stranger, not by v2-gate");
}

#[test]
fn a_kept_user_gets_no_new_right_and_statuses_stay_while_neither_lands() {
    let rule = json!({
        PUSH: ["Owner", "v2-bot"], MERGE: ["v2-bot"],
        "enable_status_check": true, CONTEXTS: ["gate"],
    });
    let none = rules().fields(Holder::None, &rule);
    assert_eq!((&none[PUSH], &none[MERGE]), (&json!(["Owner"]), &json!([])));
    assert!(none.get(CONTEXTS).is_none() && none.get("required_approvals").is_none());
    let v3 = rules().fields(V3, &rule);
    assert_eq!(v3[MERGE], json!([]));
    assert_eq!(v3["enable_status_check"], json!(false));
    // The forge's own order of names, and an empty list that it leaves out.
    let stored = json!({"a": ["V3-lander", "owner"], "b": true});
    let same = json!({"a": ["owner", "v3-lander"], "b": true, "c": [], "d": false});
    assert!(holds(&stored, &same));
    assert!(!holds(&stored, &json!({"a": ["owner"]})));
}

#[test]
fn the_landers_queue_and_health_are_read_for_one_repository() {
    let text = include_str!(
        "../../../../contracts/lander/cmd.lander.pending.v1.examples/ok/two-asks.json"
    );
    let asks = serde_json::from_str::<Value>(text).unwrap()["result"].take();
    let value = json!({"repo": "hgl-ai", "asks": asks});
    assert_eq!(queue(&value, "hgl-ai").unwrap(), (2, true));
    assert!(queue(&value, "other").is_err());
    assert!(queue(&json!({"repo": "other"}), "other").is_err());

    let row = |detail: &str| {
        vec![
            Check::ok("lander", "version 1"),
            Check::ok("lander landing", detail),
        ]
    };
    let all = row("one: no new mark; see it | two: behind");
    assert_eq!(
        trouble(&all, "one").unwrap().as_deref(),
        Some("no new mark; see it")
    );
    assert_eq!(trouble(&all, "two").unwrap().as_deref(), Some("behind"));
    assert_eq!(trouble(&all, "on").unwrap(), None);
    assert_eq!(
        trouble(&row("no landing deferred by an error"), "one").unwrap(),
        None
    );
    assert!(trouble(&all[..1], "one").is_err());
}
