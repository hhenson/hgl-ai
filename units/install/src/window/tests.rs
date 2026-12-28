//! The forge and both stacks, played. Every step looks who can land.
use super::*;
use hgl_ai_kit::{About, Draft, hub::memory::MemoryHub};
use std::collections::BTreeMap;

/// The shared repository. `late` is a push of v3 that is still on its way, with the mark
/// that it names.
struct World {
    seen: Seen,
    late: Option<String>,
    v2: Halt,
    v3: Lander,
    guard: Result<&'static str, &'static str>,
    rules: Rules,
    now: i64,
    forge_since: i64,
    reconciled: Option<&'static str>,
    despite: Option<&'static str>,
    record: Record,
}

fn rules() -> Rules {
    Rules {
        v2: Side {
            principal: "v2-bot".into(),
            statuses: vec![],
            status_writer: "v2-gate".into(),
            status_head: Some("h2".into()),
        },
        v3: Side {
            principal: "v3-lander".into(),
            ..Side::default()
        },
        keep: vec!["owner".into()],
    }
}

fn mark(at: &str) -> Option<Mark> {
    Some(Mark {
        at: at.into(),
        receiver: "r1".into(),
        lands: false,
    })
}

/// v2 while a mode of it is on.
fn on() -> Halt {
    Halt {
        lands: true,
        act: vec!["v2: switch it off".into()],
        unknown: vec![],
    }
}

fn read(place: u64, stated: Option<&str>) -> Checkpoint {
    Checkpoint {
        made: "s".into(),
        place,
        stated: stated.map(str::to_owned),
    }
}

fn gate(by: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    [("h2".into(), [("gate".into(), by.into())].into())].into()
}

fn recovered(at: &str) -> Option<Recovery> {
    Some(Recovery {
        receiver: "r1".into(),
        mark: at.into(),
    })
}

impl World {
    /// v3 has the window and serves the repository. v2 is off, and knows this main.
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
            seen: Seen {
                rule,
                main: "c1".into(),
                mark: mark("m1"),
                may_write: vec!["v2-bot".into(), "v3-lander".into()],
                statuses: gate("v2-gate"),
            },
            late: None,
            v2: Halt::default(),
            v3: Lander {
                running: true,
                asks: Some(0),
                tail: Some(4),
                read: Some(read(4, None)),
                ..Lander::default()
            },
            guard: Ok("r1"),
            rules: rules(),
            now: 7,
            forge_since: 1,
            reconciled: Some("c1"),
            despite: None,
            record: Record::new("o/one"),
        }
    }

    /// The same with v3 stopped here and its recovery stated.
    fn stopped() -> Self {
        let mut w = Self::new();
        w.v3.followed = true;
        w.v3.recovery = recovered("m1");
        w
    }

    fn enabled(&self) -> Vec<Holder> {
        let rules = rules();
        let on = [
            (V2, self.v2.lands),
            (V3, self.v3.running && !self.v3.followed),
        ];
        let on = on.into_iter().filter(|(_, on)| *on);
        let may = on.filter(|(stack, _)| rules.may(*stack, &self.seen.rule));
        may.map(|(stack, _)| stack).collect()
    }

    fn judge(&mut self, to: Holder) -> Verdict {
        let sender = Sender {
            administrator: "hgl-v3-tmp-1".into(),
            forge: "f".into(),
        };
        let look = Look {
            forge: &self.seen,
            guard: self.guard,
            sender: &sender,
            forge_since: self.forge_since,
            v2: &self.v2,
            v3: &self.v3,
            reconciled: self.reconciled,
            despite: self.despite.map(|why| ("operator", why)),
        };
        // As a run does with what it reads first.
        self.record.read_back(&self.seen.rule);
        self.record.judge(&self.rules, &look, to, self.now)
    }

    /// The forge stores the rule. The record went through its file before that.
    fn store(&mut self, holder: Holder) {
        // Nothing can land at a write, whichever way it ends.
        assert!(self.enabled().is_empty());
        for (key, value) in rules().fields(holder).as_object().unwrap() {
            self.seen.rule[key] = value.clone();
        }
        assert!(self.enabled().len() < 2);
        self.record.late = None;
        self.restart();
    }

    fn restart(&mut self) {
        let text = serde_json::to_string(&self.record).unwrap();
        self.record = serde_json::from_str(&text).unwrap();
        self.record.fence(self.now);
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
        let named = self.late.take();
        let is = self.seen.mark.as_ref().map(|m| m.at.clone());
        let taken = rules().may(V3, &self.seen.rule) && is == named;
        if taken {
            (self.seen.main, self.seen.mark) = ("late".into(), mark("late-mark"));
        }
        taken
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
    says(&w.judge(V2), "set `followed = true`");
    w = World::stopped();
    let (writes, verdict) = w.run(V2);
    // Nobody first, then v2. The approvals, the signing and another's status stay.
    assert_eq!(writes, [Holder::None, V2]);
    assert_eq!(verdict.next, Next::Done);
    for (key, now) in [
        (PUSH, json!(["v2-bot"])),
        (MERGE, json!(["v2-bot"])),
        (CONTEXTS, json!(["license"])),
        ("required_approvals", json!(2)),
        ("require_signed_commits", json!(true)),
    ] {
        assert_eq!(w.seen.rule[key], now, "{key}");
    }

    // v2 lands its fix. That is its own window's, and no landing of v3.
    w.v2 = on();
    w.reconciled = None;
    assert_eq!(w.enabled(), [V2]);
    w.seen.main = "c2".into();
    let (writes, verdict) = w.run(V2);
    assert!(writes.is_empty() && verdict.next == Next::Done);
    assert_eq!(
        verdict.notes,
        ["main went from c1 to c2 in the window of v2"]
    );
    assert_eq!(verdict.enabled, [V2]);

    says(&w.judge(V3), "v2: switch it off");
    w.v2 = Halt::default();
    // The right goes at once. v3 gets it when it has recorded where v2 left main.
    let (writes, verdict) = w.run(V3);
    assert_eq!(writes, [Holder::None]);
    says(&verdict, "--reconciled c2");
    w.v3.read = Some(read(4, Some("c1")));
    says(&w.judge(V3), "--reconciled c2");
    // Its operator's word is not enough where v2 has moved main, nor is a landing alone.
    w.reconciled = Some("c2");
    says(&w.judge(V3), "whether v3's lander has recorded that main");
    w.v3.read = Some(read(4, Some("c2")));
    w.reconciled = None;
    says(&w.judge(V3), "--reconciled c2");
    w.reconciled = Some("c2");
    let (writes, verdict) = w.run(V3);
    assert_eq!((writes, verdict.next), (vec![V3], Next::Done));
    assert_eq!(w.seen.rule[PUSH], json!(["v3-lander"]));
    assert_eq!(w.seen.rule[MERGE], json!([]));
    assert_eq!(w.seen.rule[CONTEXTS], json!(["license"]));
    w.v3.followed = false;
    assert_eq!(w.enabled(), [V3]);
    assert_eq!(w.judge(V3).next, Next::Done);
    let holders: Vec<_> = w.record.windows.iter().map(|w| w.holder).collect();
    assert_eq!(holders, [V2, V3]);
}

#[test]
fn v3_keeps_its_right_until_its_lander_states_that_nothing_is_left() {
    // A lander that runs, has no ask and follows is no proof: an override has no ask.
    let mut w = World::stopped();
    w.v3.recovery = None;
    says(&w.judge(V2), "states no result of its recovery yet");
    says(
        &w.judge(Holder::None),
        "states no result of its recovery yet",
    );
    // One for another mark or another repository's receiver.
    w.v3.recovery = recovered("m0");
    says(&w.judge(V2), "another mark or repository");
    w.v3.recovery = recovered("m1").map(|r| Recovery {
        receiver: "r2".into(),
        ..r
    });
    says(&w.judge(V2), "another mark or repository");
    w.v3.recovery = recovered("m1");
    w.v3.asks = Some(1);
    says(&w.judge(V2), "1 open land asks");
    w.v3.asks = None;
    says(&w.judge(V2), "has no queue of this repository");
    w.v3.asks = Some(0);
    assert_eq!(w.run(V2).1.next, Next::Done);
}

#[test]
fn a_mark_that_is_gone_is_never_a_fence() {
    let mut w = World::stopped();
    w.seen.mark = None;
    says(&w.judge(V2), "another mark or repository");
    // Known from an earlier look, it is missed whoever has the window.
    let mut w = World::stopped();
    assert_eq!(w.run(V2).1.next, Next::Done);
    w.seen.mark = None;
    for to in [V2, V3, Holder::None] {
        says(&w.judge(to), "v3's mark is gone");
        says(&w.judge(to), "v3's mark is gone");
    }
}

#[test]
fn a_late_push_changes_nothing_after_the_fence_or_the_close() {
    // The lander moved the mark before it stated its recovery.
    let mut w = World::stopped();
    w.late = Some("m0".into());
    assert!(!w.arrives());
    // One that names the mark which is there finds no right.
    w.late = Some("m1".into());
    assert_eq!(w.run(V2).1.next, Next::Done);
    assert!(!w.arrives());
    // Before the right went it could land, and then the recovery is of another mark.
    let mut w = World::stopped();
    w.late = Some("m1".into());
    assert!(w.arrives());
    says(&w.judge(V2), "another mark or repository");
}

#[test]
fn main_that_moved_at_either_write_stops_the_run() {
    for at in [Holder::None, V2] {
        let mut w = World::stopped();
        if at == V2 {
            assert_eq!(w.judge(V2).next, Next::Write(Holder::None));
            w.store(Holder::None);
        }
        assert_eq!(w.judge(V2).next, Next::Write(at));
        // The forge had taken a push before the rule changed.
        (w.seen.main, w.seen.mark) = ("c9".into(), mark("m9"));
        w.store(at);
        says(&w.judge(V2), "main was c1 and is c9");
        w.restart();
        // It is not enough to run again: v2's records have to have that main.
        says(&w.judge(V2), "--reconciled c9");
        w.reconciled = Some("c9");
        // And the lander's result has to be of the mark that is there.
        says(&w.judge(V2), "another mark or repository");
        w.v3.recovery = recovered("m9");
        assert_eq!(w.run(V2).1.next, Next::Done);
        assert_eq!(w.record.v2_main.as_deref(), Some("c9"));
    }
}

#[test]
fn a_change_that_has_not_ended_needs_both_still_stopped() {
    let mut w = World::stopped();
    assert_eq!(w.judge(V2).next, Next::Write(Holder::None));
    w.store(Holder::None);
    assert_eq!(w.judge(V2).next, Next::Write(V2));
    w.store(V2);
    // The rule is there. An error of the stack that gets it counts all the same.
    w.v2.unknown = vec!["v2: cannot read its settings".into()];
    says(&w.judge(V2), "cannot read its settings");
    // So does a recovery that v2's own check finds unfinished.
    w.v2 = Halt {
        act: vec!["v2: lander recovery: unfinished work".into()],
        ..Halt::default()
    };
    says(&w.judge(V2), "unfinished work");
    w.v2 = Halt::default();
    assert_eq!(w.judge(V2).next, Next::Done);
    // While it stays stopped, the next step is to switch it on.
    w.v2.act = vec!["v2: lander recovery: unfinished work".into()];
    says(&w.judge(V2), "unfinished work");
    w.v2.act.clear();
    // And what is not known of a holder is shown later too.
    w.v2.unknown = vec!["v2: cannot read its settings".into()];
    says(&w.judge(V2), "cannot read its settings");
}

#[test]
fn a_run_that_ends_at_any_write_is_finished_by_the_next() {
    // Whether the write came through before the run ended, or did not.
    for stored in [[false, false], [false, true], [true, false], [true, true]] {
        let mut w = World::stopped();
        for (stored, holder) in stored.into_iter().zip([Holder::None, V2]) {
            assert_eq!(w.judge(V2).next, Next::Write(holder));
            if !stored {
                w.restart();
                // It could still come, as long as the forge runs on.
                says(&w.judge(V2), "Restart the forge's service");
                // One in the same second may have been before the administrator was gone.
                w.forge_since = w.now;
                says(&w.judge(V2), "Restart the forge's service");
                w.now += 10;
                w.forge_since = w.now;
                assert_eq!(w.judge(V2).next, Next::Write(holder));
            }
            w.store(holder);
        }
        assert_eq!(w.judge(V2).next, Next::Done);
        assert_eq!(w.seen.rule[PUSH], json!(["v2-bot"]));
        assert_eq!(w.record.intent, None);
    }
}

#[test]
fn a_write_that_arrives_late_leaves_one_holder_or_none() {
    // Each write of an earlier run, on the rule of each later one.
    for late in [V2, V3, Holder::None] {
        for now in [V2, V3, Holder::None] {
            let first = World::new().seen.rule;
            let sent = rules().fields(late);
            let mut rule = first.clone();
            for fields in [rules().fields(now), sent] {
                for (key, value) in fields.as_object().unwrap() {
                    rule[key] = value.clone();
                }
            }
            for stack in [V2, V3] {
                assert_eq!(rules().may(stack, &rule), stack == late);
            }
        }
    }
}

#[test]
fn a_turn_can_change_its_mind_between_the_writes() {
    let mut w = World::stopped();
    assert_eq!(w.judge(V2).next, Next::Write(Holder::None));
    w.store(Holder::None);
    let (writes, verdict) = w.run(V3);
    assert_eq!((writes, verdict.next), (vec![V3], Next::Done));
    let (writes, verdict) = w.run(Holder::None);
    assert_eq!((writes, verdict.next), (vec![Holder::None], Next::Done));
    assert_eq!(w.seen.rule[PUSH], json!([]));
}

#[test]
fn a_stale_repair_that_lets_both_push_is_named_and_undone() {
    let mut w = World::new();
    // v2's schedule put its lander back, from the settings before.
    w.seen.rule[PUSH] = json!(["v2-bot", "v3-lander"]);
    let verdict = w.judge(V3);
    // Also while v2 runs nowhere.
    assert!(verdict.notes[0].contains("BOTH v2 AND v3 HAVE THE RIGHT"));
    says(&verdict, "set `followed = true`");
    assert_eq!((verdict.rights, verdict.enabled), (vec![V2, V3], vec![V3]));
    w.v2 = on();
    assert_eq!(w.judge(V3).enabled, [V2, V3]);
    w.v3.running = false;
    assert_eq!(w.judge(V3).enabled, [V2]);
    // Who may not write in the repository lands nothing, whatever the rule says.
    w.seen.may_write = vec!["v3-lander".into()];
    assert!(w.judge(V3).enabled.is_empty());
    w.seen.may_write.push("v2-bot".into());
    // With both stopped v3 gets it back. What its lander owes stays its own.
    w.v2 = Halt::default();
    w.v3.followed = true;
    says(&w.judge(V2), "states no result of its recovery yet");
    // v2 could land beside it, so only v3's own statement says that v3 knows this main.
    let (writes, verdict) = w.run(V3);
    assert_eq!(writes, [Holder::None]);
    says(&verdict, "whether v3's lander has recorded that main");
    w.v3.read = Some(read(4, Some("c1")));
    assert_eq!(w.run(V3).0, [V3]);
    assert_eq!(w.seen.rule[PUSH], json!(["v3-lander"]));
}

#[test]
fn a_repair_that_took_the_window_for_v2_alone_is_closed_first() {
    let mut w = World::stopped();
    assert_eq!(w.run(V2).1.next, Next::Done);
    assert_eq!(w.run(V3).0, [Holder::None, V3]);
    w.seen.rule[PUSH] = json!(["owner", "v2-bot"]);
    // That its rule is there makes it no window of v2: the record says v3.
    w.v3.unknown = vec!["v3's lander: no answer".into()];
    says(&w.judge(V2), "no answer");
    w.v3.unknown.clear();
    // Nor does it settle what v3's lander owes: v3 is on no list, and followed and quiet.
    w.v3.recovery = None;
    for push in [json!(["owner", "v2-bot"]), json!(["owner"])] {
        w.seen.rule[PUSH] = push;
        for to in [V2, Holder::None] {
            says(&w.judge(to), "states no result of its recovery yet");
        }
    }
    // What v3 was known to have before that counts no more, though main is the same.
    says(&w.judge(V3), "whether v3's lander has recorded that main");
    w.v3.read = Some(read(4, Some("c1")));
    assert_eq!(w.run(V3).0, [V3]);
}

#[test]
fn without_a_record_nobody_knows_that_v3_owes_nothing() {
    let mut w = World::stopped();
    w.seen.rule[PUSH] = json!(["owner"]);
    (w.v3.recovery, w.v3.asks) = (None, None);
    says(&w.judge(V2), "states no result of its recovery yet");
    says(&w.judge(V2), "has no queue of this repository");
    assert_eq!(w.run(V3).1.next, Next::Done);
}

#[test]
fn another_receiver_needs_another_mark() {
    let mut w = World::stopped();
    assert_eq!(w.run(V2).1.next, Next::Done);
    assert_eq!(w.run(V3).1.next, Next::Done);
    // As after `renew`, or for another repository in its place.
    w.guard = Ok("r2");
    says(&w.judge(V2), "of another receiver than the live one");
    // A run for v3 with that mark does not make it one of the new receiver.
    assert_eq!(w.run(V3).1.next, Next::Done);
    says(&w.judge(V2), "of another receiver than the live one");
    // Nor does a first run, which knows of no receiver before.
    w.record = Record::new("o/one");
    says(&w.judge(V2), "of another receiver than the live one");
    w.seen.mark = mark("m2").map(|m| Mark {
        receiver: "r2".into(),
        ..m
    });
    w.v3.recovery = Some(Recovery {
        receiver: "r2".into(),
        mark: "m2".into(),
    });
    assert_eq!(w.run(V2).1.next, Next::Done);
}

#[test]
fn neither_gets_the_window_from_what_is_not_known() {
    for right in [json!([]), json!(["v3-lander"])] {
        for to in [V2, V3] {
            let mut w = World::stopped();
            w.seen.rule[PUSH] = right.clone();
            w.v3.unknown = vec!["v3's lander: the hub does not answer".into()];
            says(&w.judge(to), "the hub does not answer");
            w.v3.unknown.clear();
            w.guard = Err("the hook is another");
            says(&w.judge(to), "the hook is another");
        }
    }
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
        let mut w = World::stopped();
        w.seen.rule[key] = value;
        says(&w.judge(V2), why);
    }
}

#[test]
fn a_stack_that_could_not_write_or_whose_status_is_not_seen_gets_no_window() {
    let mut w = World::stopped();
    w.seen.may_write = vec!["v3-lander".into()];
    says(&w.judge(V2), "v2-bot may not write");
    w.seen.may_write = vec!["V2-bot".into()];
    says(&w.judge(V3), "v3-lander may not write");
    w.rules.v2.statuses = vec!["gate".into()];
    w.seen.rule[CONTEXTS] = json!(["license", "gate"]);
    w.seen.statuses.clear();
    says(&w.judge(V2), "who writes the status gate of v2");
    w.seen.statuses = gate("stranger");
    says(&w.judge(V2), "is by stranger, not by v2-gate");
}

#[test]
fn a_person_changes_the_statuses_and_no_write_has_them() {
    let mut w = World::stopped();
    w.rules.v2.statuses = vec!["gate".into()];
    // v3 loses its right first, and what its window requires stays until then.
    let (writes, verdict) = w.run(V2);
    assert_eq!(writes, [Holder::None]);
    says(&verdict, "does not require the status gate of v2");
    w.seen.rule[CONTEXTS] = json!(["license", "gate"]);
    w.seen.rule["enable_status_check"] = json!(false);
    says(&w.judge(V2), "does not require the status gate of v2");
    w.seen.rule["enable_status_check"] = json!(true);
    assert_eq!(w.run(V2).1.next, Next::Done);
    let (writes, verdict) = w.run(V3);
    assert_eq!(writes, [Holder::None]);
    says(
        &verdict,
        "requires the status gate, which v3 does not write",
    );
    w.seen.rule[CONTEXTS] = json!(["license"]);
    assert_eq!(w.run(V3).1.next, Next::Done);
    for holder in [V2, V3, Holder::None] {
        let fields = w.rules.fields(holder);
        assert!(fields.get(CONTEXTS).is_none() && fields.get("enable_status_check").is_none());
    }
}

#[test]
fn a_kept_user_is_no_stranger_and_is_never_sent() {
    let mut w = World::stopped();
    let verdict = w.judge(V2);
    assert_eq!(verdict.next, Next::Write(Holder::None));
    // Sent again it would undo that somebody took it off in that moment.
    assert!(verdict.notes[0].contains("owner (push_whitelist_usernames), owner (merge"));
    // Nor is any other field, which somebody could have changed in that moment.
    for holder in [V2, V3, Holder::None] {
        let fields = w.rules.fields(holder);
        assert!(!fields.to_string().contains("owner"));
        let mut sent: Vec<_> = fields.as_object().unwrap().keys().collect();
        sent.sort();
        assert_eq!(sent, [MERGE, PUSH]);
    }
    w.store(Holder::None);
    assert_eq!(w.run(V2).1.next, Next::Done);
    // A person puts it back, and the window is in order all the same.
    w.seen.rule[PUSH] = json!(["Owner", "v2-bot"]);
    assert_eq!(w.judge(V2).next, Next::Done);
    // The forge's own order of names, and an empty list that it leaves out.
    let stored = json!({"a": ["V3-lander", "owner"], "b": true});
    let same = json!({"a": ["owner", "v3-lander"], "b": true, "c": [], "d": false});
    assert!(holds(&stored, &same));
    assert!(!holds(&stored, &json!({"a": ["owner"]})));
}

#[test]
fn a_queue_that_breaks_its_contract_is_not_an_empty_one() {
    let text =
        include_str!("../../../../contracts/lander/doc.lander.queue.v1.examples/ok/two-asks.json");
    let value: Value = serde_json::from_str(text).unwrap();
    assert_eq!(queue(&value, "hgl-ai").unwrap(), 2);
    assert!(queue(&value, "other").is_err());
    assert_eq!(
        queue(&json!({"repo": "other", "asks": []}), "other").unwrap(),
        0
    );
    for bad in [
        json!({"repo": "other"}),
        json!({"repo": "other", "asks": [{"pr": 1}]}),
    ] {
        assert!(queue(&bad, "other").is_err(), "{bad}");
    }
    // As the lander names the document of such a repository.
    assert_eq!(key_token("hgl_std").unwrap(), "hgl_5fstd");
}

/// What a landing is about, as the lander names it.
fn about(repo: &str) -> About {
    About {
        repo: Some(repo.into()),
        pr: Some(1),
        head: Some("d".repeat(40)),
        ..About::default()
    }
}

#[tokio::test]
async fn only_a_whole_read_says_which_landing_is_the_newest() {
    let (memory, _) = MemoryHub::scripted();
    let hub = memory.connect("lander");
    let sha = |c: char| c.to_string().repeat(40);
    let landed = |repo: &str, main: char| {
        let body = json!({
            "merge": {"merge_commit": sha(main), "resulting_main": sha(main)},
            "units": [], "mark": "followed",
        });
        Draft::new(LANDED, body).about(about(repo))
    };
    let from = async |after: &Checkpoint| {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(9);
        let landed = statements(&hub, "one", after, deadline).await.unwrap();
        landed.read
    };
    let read = async || from(&Checkpoint::default()).await;
    assert_eq!(read().await.stated, None);
    hub.publish(landed("one", 'a')).await.unwrap();
    hub.publish(landed("one", 'b')).await.unwrap();
    hub.publish(landed("two", 'c')).await.unwrap();
    assert_eq!(read().await.stated, Some(sha('b')));
    // The next one goes on from there, with what it had.
    let three = read().await;
    assert_eq!(three.place, 3);
    hub.publish(landed("two", 'c')).await.unwrap();
    let four = from(&three).await;
    assert_eq!((four.place, four.stated), (4, Some(sha('b'))));
    // One that breaks its contract is the newest all the same, and says nothing.
    let mut bad = landed("one", 'd');
    bad.body["units"] = json!("x");
    hub.publish(bad).await.unwrap();
    assert_eq!(read().await.stated, None);
    hub.publish(landed("one", 'e')).await.unwrap();
    assert_eq!(read().await.stated, Some(sha('e')));
    // So does one that names no pull request, or no commit as its head.
    let whole = about("one");
    for part in [
        About {
            pr: None,
            ..whole.clone()
        },
        About {
            head: None,
            ..whole.clone()
        },
        About {
            head: Some(sha('0')),
            ..whole.clone()
        },
    ] {
        let mut bad = landed("one", 'd');
        bad.about = Some(part.clone());
        hub.publish(bad).await.unwrap();
        assert_eq!(read().await.stated, None, "{part:?}");
        hub.publish(landed("one", 'e')).await.unwrap();
        assert_eq!(read().await.stated, Some(sha('e')));
    }
    // What cannot be read could be a newer one, and so could what is gone.
    let place = memory.inject(LANDED, b"no envelope".to_vec());
    assert_eq!(read().await.stated, None);
    hub.publish(landed("two", 'f')).await.unwrap();
    memory.remove(&place);
    assert_eq!(read().await.stated, None);
}

#[test]
fn the_operators_word_goes_past_a_silent_lander_and_past_nothing_else() {
    // v3 with the right, followed or stopped, and no result of its lander.
    let silent = |followed: bool| {
        let mut w = World::new();
        (w.v3.followed, w.v3.running) = (followed, followed);
        w
    };
    type Change = fn(&mut World);
    let refused: [(&str, Change); 12] = [
        ("states no result of its recovery yet", |w| w.despite = None),
        ("1 open land asks", |w| w.v3.asks = Some(1)),
        ("has no queue of this repository", |w| w.v3.asks = None),
        ("v3's lander reports: not settled", |w| {
            w.v3.trouble = Some("not settled".into());
        }),
        // It serves the repository, so it can push at any time.
        ("set `followed = true`", |w| {
            (w.v3.followed, w.v3.running) = (false, true);
        }),
        ("whether it runs", |w| {
            w.v3.unknown = vec!["v3's lander: nobody says whether it runs".into()];
        }),
        // Where it does answer, its answer counts.
        ("another mark or repository", |w| {
            w.v3.recovery = recovered("m0")
        }),
        ("v3's mark is gone", |w| {
            (w.record.mark, w.seen.mark) = (Some("m1".into()), None);
        }),
        // Nor does a first run take a mark that was never there for one.
        ("--despite needs v3's mark", |w| w.seen.mark = None),
        ("of another receiver than the live one", |w| {
            w.guard = Ok("r2")
        }),
        ("the hook is another", |w| {
            w.guard = Err("the hook is another")
        }),
        ("v2: switch it off", |w| w.v2 = on()),
    ];
    for followed in [true, false] {
        for to in [V2, Holder::None] {
            for (why, change) in refused {
                let mut w = silent(followed);
                w.despite = Some("urgent");
                change(&mut w);
                says(&w.judge(to), why);
                assert!(w.record.despite.is_empty() && w.record.owes, "{why}");
            }
            let mut w = silent(followed);
            w.despite = Some("urgent");
            let verdict = w.judge(to);
            assert_eq!(verdict.next, Next::Write(Holder::None));
            assert!(verdict.notes[0].starts_with("NOT PROVEN: "));
            assert!(w.record.owes);
            w.store(Holder::None);
            let (_, verdict) = w.run(to);
            assert_eq!(verdict.next, Next::Done);
            // Once, for the whole change.
            let health = match followed {
                true => "it names nothing of the repository",
                false => "the lander is stopped, so it was not asked",
            };
            let word = Despite {
                who: "operator".into(),
                at: 7,
                why: "urgent".into(),
                to,
                main: "c1".into(),
                queue: "no open ask".into(),
                health: health.into(),
                mark: "m1".into(),
            };
            assert_eq!(w.record.despite, [word]);
        }
    }
}

#[test]
fn the_operators_word_is_for_one_change_and_has_to_hold_up_to_its_end() {
    let mut w = World::stopped();
    (w.v3.recovery, w.despite) = (None, Some("urgent"));
    assert_eq!(w.judge(V2).next, Next::Write(Holder::None));
    w.store(Holder::None);
    // Each step asks again, also in the next run.
    w.v3.trouble = Some("not settled".into());
    says(&w.judge(V2), "v3's lander reports: not settled");
    w.v3.trouble = None;
    w.v3.asks = None;
    says(&w.judge(V2), "has no queue of this repository");
    w.v3.asks = Some(0);
    w.despite = None;
    says(&w.judge(V2), "states no result of its recovery yet");
    // Another target is another change, with its own line in the record.
    w.despite = Some("no hurry");
    assert_eq!(w.run(Holder::None).1.next, Next::Done);
    w.despite = None;
    says(&w.judge(V2), "states no result of its recovery yet");
    w.despite = Some("urgent again");
    assert_eq!(w.run(V2).1.next, Next::Done);
    let words: Vec<_> = w
        .record
        .despite
        .iter()
        .map(|d| (d.why.as_str(), d.to))
        .collect();
    let all = [
        ("urgent", V2),
        ("no hurry", Holder::None),
        ("urgent again", V2),
    ];
    assert_eq!(words, all);
}

#[test]
fn what_v3_could_do_after_the_operators_word_needs_another_one() {
    let mut w = World::stopped();
    (w.v3.recovery, w.despite) = (None, Some("urgent"));
    assert_eq!(w.run(V2).1.next, Next::Done);
    w.despite = None;
    assert_eq!(w.judge(V2).next, Next::Done);
    // Both have the right for a moment, and then v2 alone, as after its window.
    let alone = w.seen.rule[PUSH].take();
    w.seen.rule[PUSH] = json!(["v2-bot", "v3-lander"]);
    let mut seen = w.record.clone();
    w.judge(V2);
    seen = seen.seen(&w.record);
    w.record = seen;
    w.seen.rule[PUSH] = alone;
    says(&w.judge(V2), "states no result of its recovery yet");
    w.despite = Some("again");
    w.v3.trouble = Some("not settled".into());
    says(&w.judge(V2), "v3's lander reports: not settled");
    w.v3.trouble = None;
    assert_eq!(w.judge(V2).next, Next::Done);
    assert_eq!(w.record.despite.len(), 2);
}

#[test]
fn after_the_operators_word_v3_has_to_state_its_main_itself() {
    let mut w = World::stopped();
    (w.v3.recovery, w.despite) = (None, Some("urgent"));
    assert_eq!(w.run(V2).1.next, Next::Done);
    // The window is v2's from then on, with no further word.
    w.despite = None;
    assert_eq!(w.judge(V2).next, Next::Done);
    // A push that was on its way finds no right.
    w.late = Some("m1".into());
    assert!(!w.arrives());
    let (writes, verdict) = w.run(V3);
    assert_eq!(writes, [Holder::None]);
    says(&verdict, "whether v3's lander has recorded that main");
    w.v3.read = Some(read(4, Some("c1")));
    assert_eq!(w.run(V3).1.next, Next::Done);
    // What was known of v3 before such a word does not count after it.
    assert_eq!(w.record.v3_main.as_deref(), Some("c1"));
    w.despite = Some("urgent");
    assert_eq!(w.run(V2).1.next, Next::Done);
    w.despite = None;
    // Its lander stated this very main before that word. An attempt that landed after it would
    // have moved main, and one that did not is v3's own to settle.
    assert_eq!(w.record.v3_main, None);
    assert_eq!(w.run(V3).1.next, Next::Done);
    // One that did land, just before the right went.
    w.v3.recovery = None;
    w.despite = Some("urgent");
    w.late = Some("m1".into());
    assert!(w.arrives());
    w.reconciled = Some("late");
    assert_eq!(w.run(V2).1.next, Next::Done);
    w.despite = None;
    says(&w.run(V3).1, "whether v3's lander has recorded that main");
    // Its statement is on the hub, and not all of that is read yet.
    w.v3.read = Some(read(3, None));
    says(&w.judge(V3), "are read up to 3 of 4");
    w.v3.read = Some(read(4, Some("late")));
    assert_eq!(w.run(V3).1.next, Next::Done);
    // v3 has the right again, so the next change needs a result or another word.
    says(&w.judge(V2), "states no result of its recovery yet");
}

#[test]
fn the_words_of_the_command() {
    let read = |words: &[&'static str]| Words::read(words);
    assert_eq!(read(&[]).unwrap(), Words::default());
    let all = Words {
        to: Some(V2),
        reconciled: Some("c1"),
        despite: Some("urgent"),
    };
    let words = ["--to", "v2", "--despite", "urgent", "--reconciled", "c1"];
    assert_eq!(read(&words).unwrap(), all);
    read(&["--to", "none", "--despite", "urgent"]).unwrap();
    for bad in [
        &["--to"][..],
        &["--to", "v4"],
        &["--to", "v2", "--to", "v3"],
        &["--despite", "urgent"],
        &["--to", "v3", "--despite", "urgent"],
        &["--to", "v2", "--despite"],
        &["--to", "v2", "--despite", " "],
        &["--to", "v2", "--despite", "two\nlines"],
        &["--to", "v2", "--despite", "a", "--despite", "b"],
    ] {
        assert!(read(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn the_health_of_another_repository_is_no_trouble() {
    let row = |detail: &str| [Check::warn("lander landing", detail, "see it")];
    let both = row("one: no new mark; see it | two: behind");
    let of = |name: &str| trouble(&both, name).unwrap();
    assert_eq!(of("one").as_deref(), Some("no new mark; see it"));
    assert_eq!(of("two").as_deref(), Some("behind"));
    assert_eq!(of("on"), None);
    // One that is not ok and names nothing could be of any repository.
    for unclear in [
        "",
        "the hub does not answer",
        "one: behind | x",
        "a b: behind",
    ] {
        assert!(trouble(&row(unclear), "three").is_err(), "{unclear}");
    }
    let quiet = [Check::ok(
        "lander landing",
        "no landing deferred by an error",
    )];
    assert_eq!(trouble(&quiet, "one").unwrap(), None);
    assert!(trouble(&[], "one").is_err());
}

/// A stream that was made again can have as many events as the one before.
#[tokio::test]
async fn what_was_read_of_another_stream_counts_no_more() {
    let (memory, _) = MemoryHub::scripted();
    let hub = memory.connect("lander");
    let sha = "a".repeat(40);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(9);
    let landed = |repo: &str| {
        let body = json!({
            "merge": {"merge_commit": sha, "resulting_main": sha},
            "units": [], "mark": "followed",
        });
        Draft::new(LANDED, body).about(about(repo))
    };
    hub.publish(landed("one")).await.unwrap();
    let none = Checkpoint::default();
    let first = statements(&hub, "one", &none, deadline).await.unwrap();
    let first = first.read;
    assert_eq!((first.place, &first.stated), (1, &Some(sha.clone())));
    memory.remake_stream(hgl_ai_kit::hub::EVENTS);
    hub.publish(landed("two")).await.unwrap();
    let Landed { read: again, tail } = statements(&hub, "one", &first, deadline).await.unwrap();
    assert_eq!((again.place, again.stated, tail), (1, None, 1));
    assert_ne!(again.made, first.made);
}

#[tokio::test(start_paused = true)]
async fn a_hub_that_is_too_slow_loses_nothing_of_what_was_read() {
    let tail = Place::new(hgl_ai_kit::hub::EVENTS, 9);
    let limit = Duration::from_secs(9);
    let mut from = Checkpoint::default();
    // It gives two events in each run, and then no more in time.
    for (run, place) in [2, 4, 6, 8].into_iter().enumerate() {
        let mut given = 0;
        let next = async |at: &Place| -> Result<EventStep> {
            given += 1;
            if given > 2 {
                std::future::pending::<()>().await;
            }
            Ok(EventStep::Passed(Place::new(&at.stream, at.seq + 1)))
        };
        let deadline = tokio::time::Instant::now() + limit;
        from = recorded(next, "one", from, &tail, deadline).await.unwrap();
        assert_eq!(from.place, place, "run {run}");
    }
}

#[test]
fn a_lander_in_either_slot_or_its_single_service_runs() {
    let runs = |live: &str, silent: &str| {
        pair::runs("lander", |args| {
            assert_eq!(args[..3], ["show", "-p", "LoadState,ActiveState"]);
            Ok(match args[3] {
                name if name == silent => "",
                name if name == live => "LoadState=loaded\nActiveState=activating",
                _ => "LoadState=not-found\nActiveState=inactive",
            }
            .to_owned())
        })
    };
    // Slot b runs and is not enabled, as after a move that was cut off.
    for live in [
        pair::slot("lander", "a"),
        pair::slot("lander", "b"),
        pair::single("lander"),
    ] {
        assert!(runs(&live, "").unwrap(), "{live}");
        assert!(runs("", &live).is_err(), "{live}");
    }
    assert!(!runs("", "").unwrap());
}

#[test]
fn a_mark_that_moved_outside_v3s_window_ends_the_operators_word() {
    let mut w = World::stopped();
    (w.v3.recovery, w.despite) = (None, Some("urgent"));
    assert_eq!(w.run(V2).1.next, Next::Done);
    w.despite = None;
    // v3 had the right again and landed, and v2 is alone on the lists once more.
    (w.seen.main, w.seen.mark) = ("c5".into(), mark("m5"));
    w.reconciled = Some("c5");
    (w.v3.trouble, w.v3.asks) = (Some("not settled".into()), None);
    // Only a look sees it first.
    let before = w.record.clone();
    says(&w.judge(V2), "has no queue of this repository");
    w.record = before.seen(&w.record);
    assert!(w.record.covered.is_none() && w.record.doubt);
    says(&w.judge(V2), "states no result of its recovery yet");
    (w.v3.asks, w.despite) = (Some(0), Some("again"));
    says(&w.judge(V2), "v3's lander reports: not settled");
    w.v3.trouble = None;
    assert_eq!(w.judge(V2).next, Next::Done);
}

#[test]
fn doubt_of_what_v3_has_lasts_while_it_runs() {
    let mut w = World::stopped();
    assert_eq!(w.run(V2).1.next, Next::Done);
    assert_eq!(w.run(V3).1.next, Next::Done);
    // v3 runs. For a moment v2 can land too, and moves main.
    w.v3.followed = false;
    let alone = w.seen.rule[PUSH].take();
    w.seen.rule[PUSH] = json!(["v2-bot", "v3-lander"]);
    let before = w.record.clone();
    w.judge(V3);
    w.record = before.seen(&w.record);
    w.seen.rule[PUSH] = alone;
    w.seen.main = "c7".into();
    // Its window is in order, and that says nothing of what it has.
    assert_eq!(w.judge(V3).next, Next::Done);
    assert!(w.record.doubt);
    w.v3.followed = true;
    w.reconciled = Some("c7");
    says(&w.judge(V3), "whether v3's lander has recorded that main");
    w.v3.read = Some(read(4, Some("c7")));
    assert_eq!(w.judge(V3).next, Next::Done);
    assert!(!w.record.doubt);
}

#[test]
fn a_write_on_another_forge_is_not_ended_by_a_start_of_this_one() {
    let mut w = World::stopped();
    w.record.late = Some(Sender {
        administrator: "hgl-v3-tmp-0".into(),
        forge: "another".into(),
    });
    w.record.fence(w.now);
    w.forge_since = w.now + 1;
    says(&w.judge(V2), "Restart the forge's service");
    assert!(w.record.late.is_some());
}

/// Root waits for the whole call, so what it reads has to be back before that.
#[tokio::test(start_paused = true)]
async fn the_read_ends_with_time_left_for_the_way_back() {
    for within_ms in [1000, 600_000] {
        let ask = AskLanded {
            name: "one".into(),
            hub: "h".into(),
            after: Checkpoint::default(),
            within_ms,
        };
        let started = tokio::time::Instant::now();
        // What comes before the first event is slow, and then the hub stops at the second.
        tokio::time::advance(Duration::from_millis(within_ms / 2)).await;
        let mut given = 0;
        let next = async |at: &Place| -> Result<EventStep> {
            given += 1;
            if given > 1 {
                std::future::pending::<()>().await;
            }
            Ok(EventStep::Passed(Place::new(&at.stream, at.seq + 1)))
        };
        let tail = Place::new(hgl_ai_kit::hub::EVENTS, 9);
        let read = recorded(
            next,
            "one",
            Checkpoint::default(),
            &tail,
            read_until(started, &ask),
        );
        assert_eq!(read.await.unwrap().place, 1);
        let left = Duration::from_millis(within_ms).checked_sub(started.elapsed());
        assert!(left.unwrap() >= Duration::from_millis(within_ms / 5));
    }
}

#[test]
fn the_record_has_both_lists_before_and_after_each_write() {
    let lists = |push: &[&str], merge: &[&str]| Lists {
        push: push.iter().map(|n| n.to_string()).collect(),
        merge: merge.iter().map(|n| n.to_string()).collect(),
    };
    let mut w = World::stopped();
    assert_eq!(w.judge(V2).next, Next::Write(Holder::None));
    let first = lists(&["owner", "v3-lander"], &["owner"]);
    let mut wrote = Written {
        at: 7,
        to: Holder::None,
        before: first,
        after: None,
    };
    // It is there before the write, for a run that ends in it.
    assert_eq!(w.record.writes, [wrote.clone()]);
    // One that was never sent is none.
    let mut unsent = w.record.clone();
    unsent.unsent();
    assert!(unsent.writes.is_empty() && unsent.late.is_none());
    w.store(Holder::None);
    // Somebody adds a name right after the write. The next read is the one that counts.
    w.seen.rule[PUSH] = json!(["owner"]);
    assert_eq!(w.judge(V2).next, Next::Write(V2));
    wrote.after = Some(lists(&["owner"], &[]));
    assert_eq!(w.record.writes[0], wrote);
    assert_eq!(w.record.writes[1].before, lists(&["owner"], &[]));
    w.store(V2);
    w.record.read_back(&w.seen.rule);
    let after = lists(&["v2-bot"], &["v2-bot"]);
    assert_eq!(w.record.writes[1].after, Some(after));
    // What was read first stays, whatever the rule has later.
    w.seen.rule[PUSH] = json!([]);
    w.record.read_back(&w.seen.rule);
    assert_ne!(w.record.writes[1].after, Some(lists(&[], &["v2-bot"])));
}

#[test]
fn a_write_that_was_never_sent_pushes_no_other_out_of_the_record() {
    let mut w = World::stopped();
    w.judge(V2);
    let one = w.record.writes.pop().unwrap();
    let after = Some(one.before.clone());
    let old = |at| Written {
        at,
        after: after.clone(),
        ..one.clone()
    };
    let full: Vec<_> = (0..WINDOWS as i64).map(|n| old(100 + n)).collect();
    let mut w = World::stopped();
    w.record.writes = full.clone();
    assert_eq!(w.judge(V2).next, Next::Write(Holder::None));
    let mut unsent = w.record.clone();
    unsent.unsent();
    assert_eq!(unsent.writes, full);
    // Once it may have been sent, it takes the place of the oldest.
    w.store(Holder::None);
    assert!(w.record.read_back(&w.seen.rule));
    assert_eq!(w.record.writes.len(), WINDOWS);
    assert_eq!(w.record.writes[..WINDOWS - 1], full[1..]);
    assert_eq!(w.record.writes[WINDOWS - 1].at, w.now);
    assert!(!w.record.read_back(&w.seen.rule));
}

/// Each landing of a train names the `main` after all of them.
#[tokio::test]
async fn a_train_is_stated_only_with_its_last_landing() {
    let (memory, _) = MemoryHub::scripted();
    let hub = memory.connect("lander");
    let examples = [
        include_str!(
            "../../../../contracts/lander/evt.lander.landed.v1.examples/ok/train-first.json"
        ),
        include_str!(
            "../../../../contracts/lander/evt.lander.landed.v1.examples/ok/train-second.json"
        ),
        include_str!(
            "../../../../contracts/lander/evt.lander.landed.v1.examples/ok/train-final.json"
        ),
    ];
    let mut read = Checkpoint::default();
    for (n, text) in examples.into_iter().enumerate() {
        let event: Value = serde_json::from_str(text).unwrap();
        let body = event["body"].clone();
        let main = body["merge"]["resulting_main"].as_str().map(str::to_owned);
        assert!(main.is_some() && reader::accepts("evt.lander.landed.v1", &body));
        let draft = Draft::new(LANDED, body).about(about("one"));
        hub.publish(draft).await.unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(9);
        read = statements(&hub, "one", &read, deadline).await.unwrap().read;
        assert_eq!(read.stated, main.filter(|_| n == 2), "landing {n}");
    }
}
