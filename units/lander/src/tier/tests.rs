use super::*;
use hgl_ai_kit::Place;
use serde_json::json;

fn paths<const N: usize>(items: [&str; N]) -> BTreeSet<String> {
    items.into_iter().map(String::from).collect()
}

fn labels(task: &[String], pull: &[String]) -> facts::Labels {
    let mut issue = facts::LabelHistory::default();
    let mut pr = facts::LabelHistory::default();
    issue.replace(task.to_vec());
    pr.replace(pull.to_vec());
    facts::Labels {
        issue,
        pr,
        after: 0,
    }
}

#[test]
fn repository_global_paths_extend_the_defaults_for_review_carry() {
    let mut file = json!({"landing":{"overriders":[]},"github":{"gate":{"demo":{}}}});
    let defaults = [".github/", "Cargo.toml", "Cargo.lock"];
    assert_eq!(global_paths(&file, "demo").unwrap(), defaults);
    file["github"]["gate"]["demo"]["global_paths"] = json!([]);
    assert_eq!(global_paths(&file, "demo").unwrap(), defaults);
    file["github"]["gate"]["demo"]["global_paths"] = json!(["contracts/"]);
    assert_eq!(
        global_paths(&file, "demo").unwrap(),
        ["contracts/", ".github/", "Cargo.toml", "Cargo.lock"]
    );
    file["github"]["gate"]["demo"]["global_paths"] = json!([""]);
    assert!(global_paths(&file, "demo").is_err());
}

#[test]
fn shared_landing_examples_and_invalid_settings() {
    macro_rules! example {
        ($name:literal) => {
            serde_json::from_str::<Value>(include_str!(concat!(
                "../../../../contracts/lander/file.lander.landing.v1.examples/",
                $name,
                ".json"
            )))
            .unwrap()
        };
    }
    let settings = example!("ok/tiers-and-bar");
    assert!(Gate::read(&settings, "absent").is_err());
    for mut settings in [settings, example!("ok/forge-landing")] {
        let task = ["risk:ordinary".into(), "bug".into(), "tier-1".into()];
        let unresolved = Gate::read(&settings, "hgl-ai").unwrap();
        assert!(
            unresolved
                .assess(&paths([]), &labels(&task, &["tier-2".into()]))
                .unwrap_err()
                .to_string()
                .contains("unresolved tier3_paths")
        );
        settings["github"]["gate"]["hgl-ai"]["tier3_paths"] = json!([]);
        let gate = Gate::read(&settings, "hgl-ai").unwrap();
        for files in [
            paths([]),
            paths(["README.md"]),
            paths(["docs/a.md", "x/tests/a", "src/parser_tests.rs"]),
            paths(["src/lib.rs"]),
            paths(["docs/roles.md", "src/lib.rs"]),
            paths(["tests/Cargo.toml"]),
        ] {
            let check = |pr: &[String]| gate.assess(&files, &labels(&task, pr));
            assert!(
                check(&[])
                    .unwrap_err()
                    .to_string()
                    .contains("missing PR tier")
            );
            assert!(
                check(&["tier-1".into()])
                    .unwrap_err()
                    .to_string()
                    .contains("minimum 2")
            );
            assert_eq!(
                check(&["TIER-2".into()]).unwrap(),
                Assessment {
                    tier: 2,
                    review_receipt: true,
                    bar: None
                }
            );
        }
    }
    for bad in [
        example!("bad/bar-unknown"),
        example!("bad/gpt-review-waiver-true"),
        example!("bad/hosted-unknown"),
        example!("bad/left-out-without-processor"),
        example!("bad/no-overriders"),
        example!("bad/train-wait-zero"),
    ] {
        assert!(!schema::accepts("file.lander.landing.v1", &bad));
    }
}

#[test]
fn tier_paths_and_precedence() {
    let gate = Gate::read(
        &json!({"github":{"gate":{"demo":{
        "tier3_paths":["sensitive/"], "review_receipt":false, "tiers":{"3":{"review_receipt":true}},
        "owner_bar":true, "signoff_paths":["design/"]
    }}}, "landing":{"overriders":[]}}),
        "demo",
    )
    .unwrap();
    let ordinary = ["risk:ordinary".into()];
    let two = ["tier-2".into()];
    for (files, task, mut pr) in [
        (paths(["sensitive/x"]), ordinary.to_vec(), two.to_vec()),
        (
            paths([]),
            vec!["risk:low".into(), "TiEr-3".into(), "tier-1".into()],
            two.to_vec(),
        ),
        (paths([]), vec!["RISK:Sensitive".into()], two.to_vec()),
        (
            paths([]),
            vec!["risk:ordinary".into(), "risk-high".into()],
            two.to_vec(),
        ),
        (
            paths([]),
            ordinary.to_vec(),
            vec!["tier-2".into(), "Risk-High".into()],
        ),
    ] {
        assert!(
            gate.assess(&files, &labels(&task, &pr))
                .unwrap_err()
                .to_string()
                .contains("minimum 3")
        );
        pr.push("tier-3".into());
        assert_eq!(
            gate.assess(&files, &labels(&task, &pr)).unwrap(),
            Assessment {
                tier: 3,
                review_receipt: true,
                bar: None
            }
        );
    }
    assert_eq!(
        gate.assess(&paths(["Sensitive/x"]), &labels(&ordinary, &two))
            .unwrap(),
        Assessment {
            tier: 2,
            review_receipt: false,
            bar: None
        }
    );
    assert_eq!(
        gate.assess(&paths(["design/x"]), &labels(&ordinary, &two))
            .unwrap(),
        Assessment {
            tier: 2,
            review_receipt: true,
            bar: Some(Bar::Architect)
        }
    );
    let owner = Gate {
        bar: Bar::Owner,
        ..gate
    };
    assert_eq!(
        owner.assess(&paths([]), &labels(&ordinary, &two)).unwrap(),
        Assessment {
            tier: 2,
            review_receipt: false,
            bar: Some(Bar::Owner)
        }
    );
    for task in [
        vec![],
        vec!["risk:low".into(), "risk:sensitive".into()],
        vec!["risk:any".into()],
    ] {
        assert!(owner.assess(&paths([]), &labels(&task, &two)).is_err());
    }
}

fn decode(bytes: &[u8], seq: u64) -> Message {
    Message::decode(bytes, Place::new("EVT", seq)).unwrap()
}

fn fixture() -> (Target<'static>, Vec<Message>) {
    let issue = decode(
        include_bytes!("../../../../contracts/forge/evt.forge.issue.v1.examples/ok/labelled.json"),
        1,
    );
    let mut pr = decode(
        include_bytes!("../../../../contracts/forge/evt.forge.pr.v1.examples/ok/labelled.json"),
        2,
    );
    pr.body["names"] = json!(["tier-2"]);
    let mut opened = decode(
        include_bytes!(
            "../../../../contracts/forge/evt.forge.pr.v1.examples/ok/opened-with-files.json"
        ),
        3,
    );
    opened.body["files"] = json!([]);
    opened.env.about.as_mut().unwrap().issue = Some(2385);
    let read = decode(
        include_bytes!("../../../../contracts/forge/evt.forge.pr.v1.examples/ok/read.json"),
        4,
    );
    let target = Target {
        repo: "hgl-ai",
        issue: 2385,
        pr: 2410,
        head: "1f0d3c4b5a69788796a5b4c3d2e1f00112233445",
        main: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    };
    (target, vec![issue, pr, opened, read])
}

#[test]
fn only_complete_current_forge_facts_count() {
    let (target, events) = fixture();
    let check = |events: &[Message]| facts::labels(target, events);
    assert_eq!(check(&events).unwrap().pr.current, ["tier-2"]);
    for i in 0..4 {
        let mut absent = events.to_vec();
        absent.remove(i);
        assert!(check(&absent).is_err());
    }
    let mut later = events[2].clone();
    later.env.id = "later".into();
    later.place.seq = 5;
    later.body["whole"] = json!(false);
    let mut replay = events.to_vec();
    replay.insert(0, later);
    assert!(check(&replay).is_err());
    replay[0].body["whole"] = json!(true);
    replay[0].env.about.as_mut().unwrap().head = Some("b".repeat(40));
    assert!(check(&replay).is_err());
    let mut bad = events.clone();
    bad[1].body["labels"] = json!([]);
    assert!(check(&bad).is_err());
    let mut stale = events.clone();
    stale[1].env.about.as_mut().unwrap().head = Some("b".repeat(40));
    assert!(check(&stale).is_err());
    let mut bad = events.clone();
    bad[0].env.sender = "tester".into();
    assert!(check(&bad).is_err());
    let mut removed = events.to_vec();
    removed.push(decode(
        include_bytes!("../../../../contracts/forge/evt.forge.pr.v1.examples/ok/unlabelled.json"),
        5,
    ));
    assert!(check(&removed).unwrap().pr.current.is_empty());
}

fn next(events: &mut Vec<Message>, index: usize) -> &mut Message {
    let mut m = events[index].clone();
    m.place.seq = events.len() as u64 + 1;
    m.env.id = format!("fresh-{}", m.place.seq);
    events.push(m);
    events.last_mut().unwrap()
}

fn push(events: &mut Vec<Message>, head: &str, push: u64) {
    let sync = next(events, 2);
    sync.env.about.as_mut().unwrap().head = Some(head.into());
    sync.body["kind"] = json!("pull-request-synchronized");
    sync.body["push"] = json!(push);
}

#[test]
fn draft_and_binding_are_independent_current_observations() {
    let (t, mut events) = fixture();
    let check = |events: &[Message]| facts::labels(t, events);
    // An early read can precede the binding but cannot supply one.
    events[3].place.seq = 3;
    events[2].place.seq = 4;
    assert!(check(&events).is_ok());
    events[2].env.about.as_mut().unwrap().issue = None;
    assert!(check(&events).is_err());
    events[2].env.about.as_mut().unwrap().issue = Some(t.issue + 1);
    assert!(check(&events).is_err());
    let (_, mut events) = fixture();
    for field in ["head", "pr", "issue", "repo", "draft", "sender"] {
        let mut bad = events.clone();
        let read = &mut bad[3];
        let a = read.env.about.as_mut().unwrap();
        match field {
            "head" => a.head = Some("b".repeat(40)),
            "pr" => a.pr = Some(t.pr + 1),
            "issue" => a.issue = Some(t.issue + 1),
            "repo" => a.repo = Some("other".into()),
            "draft" => read.body["draft"] = json!(null),
            "sender" => read.env.sender = "tester".into(),
            _ => unreachable!(),
        }
        assert!(check(&bad).is_err(), "{field}");
    }
    next(&mut events, 3).body["draft"] = json!(true);
    assert!(check(&events).is_err());
    next(&mut events, 3);
    assert!(check(&events).is_ok());
    next(&mut events, 3).body["draft"] = json!(true);
    assert!(check(&events).is_err());
    // Replaying the earlier non-draft read cannot reopen the gate.
    let mut old = events[3].clone();
    old.place.seq = 8;
    events.push(old);
    assert!(check(&events).is_err());
    next(&mut events, 3);
    assert!(check(&events).is_ok());
    let edit = next(&mut events, 3);
    edit.body = json!({"kind":"pull-request-edited","revision":{"updated_at":"2026-12-18T17:00:00Z","fingerprint":"a".repeat(64)}});
    assert!(check(&events).is_err());
    next(&mut events, 3);
    assert!(check(&events).is_err());
    next(&mut events, 2);
    assert!(check(&events).is_ok());
    let close = next(&mut events, 3);
    close.body = json!({"kind":"pull-request-closed","closed_at":"2026-12-18T17:00:00Z"});
    assert!(check(&events).is_err());
}

#[test]
fn returning_head_requires_a_fresh_pair_in_either_order() {
    for read_first in [false, true] {
        let (t, mut events) = fixture();
        let other = "b".repeat(40);
        push(&mut events, &other, 71);
        next(&mut events, 3).env.about.as_mut().unwrap().head = Some(other);
        for stale in [70, 71] {
            let mut replay = events.clone();
            push(&mut replay, t.head, stale);
            next(&mut replay, 3);
            assert!(facts::labels(t, &replay).is_err());
        }
        if read_first {
            next(&mut events, 3);
        } else {
            push(&mut events, t.head, 72);
        }
        assert!(facts::labels(t, &events).is_err());
        let mut replay = events[if read_first { 2 } else { 3 }].clone();
        replay.place.seq = 8;
        events.push(replay);
        assert!(facts::labels(t, &events).is_err());
        if read_first {
            push(&mut events, t.head, 72);
        } else {
            next(&mut events, 3);
        }
        assert!(facts::labels(t, &events).is_ok());
    }
}

#[test]
fn a_reopen_needs_a_new_push_read_and_labels_and_preserves_risk() {
    let (t, mut events) = fixture();
    let check = |events: &[Message]| facts::labels(t, events);
    push(&mut events, t.head, 71);
    next(&mut events, 3);
    next(&mut events, 1).body["names"] = json!(["risk-high"]);
    assert!(check(&events).unwrap().pr.high);
    let close = next(&mut events, 3);
    close.body = json!({"kind":"pull-request-closed","closed_at":"2026-12-18T17:00:00Z"});
    let mut merged = events.clone();
    merged.last_mut().unwrap().body = decode(
        include_bytes!("../../../../contracts/forge/evt.forge.pr.v1.examples/ok/merged.json"),
        8,
    )
    .body;
    // Redelivery of the original open and a historical push do not reopen.
    let mut old = events[2].clone();
    old.place.seq = 9;
    events.push(old);
    push(&mut events, t.head, 72);
    next(&mut events, 1);
    next(&mut events, 3);
    assert!(check(&events).is_err());

    next(&mut events, 2);
    for stale in [71, 72] {
        let mut replay = events.clone();
        push(&mut replay, t.head, stale);
        next(&mut replay, 1);
        next(&mut replay, 3);
        assert!(check(&replay).is_err());
    }
    for read_first in [false, true] {
        let mut fresh = events.clone();
        if read_first {
            next(&mut fresh, 3);
        }
        push(&mut fresh, t.head, 73);
        let mut missing = fresh.clone();
        next(&mut missing, 1);
        assert_eq!(check(&missing).is_ok(), read_first);
        if !read_first {
            next(&mut fresh, 3);
        }
        assert!(check(&fresh).is_err());
        next(&mut fresh, 1);
        for _ in 0..2 {
            let labels = check(&fresh).unwrap();
            assert_eq!(labels.pr.current, ["tier-2"]);
            assert!(labels.pr.high);
            fresh.reverse();
        }
    }
    next(&mut merged, 2);
    push(&mut merged, t.head, 73);
    next(&mut merged, 1);
    next(&mut merged, 3);
    assert!(check(&merged).is_err());
}

#[test]
fn risk_high_survives_omission_push_redelivery_and_restart_per_subject() {
    let gate = Gate::read(
        &json!({"github":{"gate":{"demo":{
        "tier3_paths":[], "tiers":{"2":{"review_receipt":false},"3":{"review_receipt":true}}
    }}}, "landing":{"overriders":[]}}),
        "demo",
    )
    .unwrap();
    let files = paths(["docs/a"]);
    for (issue_high, pr_high) in [(true, false), (false, true), (true, true)] {
        let (mut t, mut events) = fixture();
        assert!(
            !gate
                .assess(&files, &facts::labels(t, &events).unwrap())
                .unwrap()
                .review_receipt
        );
        for (index, high) in [(0, issue_high), (1, pr_high)] {
            if high {
                let raised = next(&mut events, index);
                raised.body["names"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!("RISK-HIGH"));
                raised.body["labels"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!(99));
            }
            next(&mut events, index);
        }
        let raised = facts::labels(t, &events).unwrap();
        assert_eq!((raised.issue.high, raised.pr.high), (issue_high, pr_high));
        assert!(
            gate.assess(&files, &raised)
                .unwrap_err()
                .to_string()
                .contains("minimum 3")
        );

        t.head = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        push(&mut events, t.head, 71);
        for i in [1, 3] {
            next(&mut events, i).env.about.as_mut().unwrap().head = Some(t.head.into());
        }
        let mut lost = events.clone();
        lost.remove(4);
        assert!(
            facts::labels(t, &lost)
                .err()
                .unwrap()
                .to_string()
                .contains("incomplete EVT history")
        );
        let raised = facts::labels(t, &events).unwrap();
        assert!(gate.assess(&files, &raised).is_err());
        let last_label = events.len() - 2;
        next(&mut events, last_label).body["names"] = json!(["tier-3"]);
        let mut old = events[last_label].clone();
        old.place.seq = events.len() as u64 + 1;
        events.push(old);
        // Restart from the retained stream in arbitrary delivery order.
        events.reverse();
        let restored = facts::labels(t, &events).unwrap();
        assert_eq!(
            (restored.issue.high, restored.pr.high),
            (issue_high, pr_high)
        );
        assert_eq!(
            gate.assess(&files, &restored).unwrap(),
            Assessment {
                tier: 3,
                review_receipt: true,
                bar: None
            }
        );
    }
}

mod visits {
    use super::*;

    fn initial() -> (Target<'static>, Vec<Message>) {
        let (t, mut events) = fixture();
        events[2].body["kind"] = json!("pull-request-synchronized");
        events[2].body["push"] = json!(71);
        events[3].body["unresolved"] = json!(0);
        events[3].env.about.as_mut().unwrap().issue = Some(t.issue);
        (t, events)
    }

    fn count(events: &mut Vec<Message>, head: &str) {
        let seq = events.len() as u64 + 1;
        let mut snapshot = decode(
            include_bytes!(
                "../../../../contracts/forge/evt.forge.review.v1.examples/ok/threads-resolved.json"
            ),
            seq,
        );
        snapshot.env.id = format!("threads-{seq}");
        snapshot.env.about.as_mut().unwrap().head = Some(head.into());
        events.push(snapshot);
    }

    fn counted() -> (Target<'static>, Vec<Message>) {
        let (t, mut events) = initial();
        // Deliver the count before the push, retaining the fixture indices.
        count(&mut events, t.head);
        events[4].place.seq = 3;
        events[2].place.seq = 4;
        events[3].place.seq = 5;
        (t, events)
    }

    // Stop at each publication. Restart from the original places even when
    // the delivery order is reversed.
    fn check(t: Target<'_>, events: &[Message], eligible: bool) {
        let gate = Gate::read(
            &json!({"github":{"gate":{"demo":{
            "tier3_paths":[], "tiers":{"2":{"review_receipt":false},"3":{"review_receipt":true}}
        }}}, "landing":{"overriders":[]}}),
            "demo",
        )
        .unwrap();
        let mut replay = events.to_vec();
        replay.sort_by_key(|m| m.place.seq);
        for _ in 0..2 {
            let decision =
                facts::labels(t, &replay).and_then(|l| gate.assess(&paths(["src/a"]), &l));
            if eligible {
                assert_eq!(
                    decision.unwrap(),
                    Assessment {
                        tier: 2,
                        review_receipt: false,
                        bar: None
                    }
                );
            } else {
                assert!(
                    decision.is_err(),
                    "unexpected waiver after {} events: {decision:?}",
                    events.len()
                );
            }
            replay.reverse();
        }
    }

    #[test]
    fn count_alone_can_end_a_visit_but_cannot_establish_the_return() {
        let (t, mut events) = counted();
        check(t, &events, true);
        count(&mut events, &"b".repeat(40));
        check(t, &events, false);
        let mut uncertain = events.clone();
        uncertain.last_mut().unwrap().body["blocking"] = Value::Null;
        count(&mut uncertain, t.head);
        check(t, &uncertain, false);
        count(&mut events, t.head);
        check(t, &events, false);
        next(&mut events, 3);
        push(&mut events, t.head, 71);
        check(t, &events, false);
    }

    #[test]
    fn thread_snapshots_allow_a_fresh_pair_in_either_order() {
        for read_first in [false, true] {
            let (t, mut events) = counted();
            let other = "b".repeat(40);
            count(&mut events, &other);
            push(&mut events, &other, 72);
            count(&mut events, t.head);
            if read_first {
                next(&mut events, 3);
            } else {
                push(&mut events, t.head, 73);
            }
            check(t, &events, false);
            if read_first {
                push(&mut events, t.head, 73);
            } else {
                next(&mut events, 3);
            }
            check(t, &events, true);
            // A redelivery of the original count at B is not a new move.
            let mut replay = events[5].clone();
            replay.place.seq = events.len() as u64 + 1;
            events.push(replay);
            check(t, &events, true);
        }
    }

    #[test]
    fn delayed_reviews_and_unrelated_counts_do_not_move_the_head() {
        let (t, mut events) = counted();
        let other = "b".repeat(40);
        let mut review = decode(
            include_bytes!(
                "../../../../contracts/forge/evt.forge.review.v1.examples/ok/changes.json"
            ),
            6,
        );
        review.env.about.as_mut().unwrap().head = Some(other.clone());
        events.push(review);
        count(&mut events, &other);
        events[6].env.about.as_mut().unwrap().pr = Some(t.pr + 1);
        count(&mut events, &other);
        events[7].env.sender = "tester".into();
        count(&mut events, &other);
        events[8].env.about.as_mut().unwrap().repo = Some("other".into());
        check(t, &events, true);
    }

    #[test]
    fn a_read_after_an_unknown_push_may_belong_to_that_push() {
        let (t, mut events) = initial();
        push(&mut events, &"b".repeat(40), 72);
        push(&mut events, t.head, 73);
        events.last_mut().unwrap().env.about.as_mut().unwrap().head = None;
        next(&mut events, 3);
        push(&mut events, t.head, 75);
        check(t, &events, false);
        next(&mut events, 3).body["draft"] = json!(true);
        check(t, &events, false);
        next(&mut events, 3);
        check(t, &events, true);
    }

    #[test]
    fn same_sha_new_push_needs_another_read_even_without_an_intervening_head() {
        for labels_changed in [false, true] {
            let (t, mut events) = initial();
            check(t, &events, true);
            if labels_changed {
                next(&mut events, 1).env.about.as_mut().unwrap().head = Some("b".repeat(40));
                next(&mut events, 1);
                check(t, &events, false);
            }
            push(&mut events, t.head, 73);
            check(t, &events, false);
            let mut old = events[3].clone();
            old.place.seq = events.len() as u64 + 1;
            events.push(old);
            check(t, &events, false);
            next(&mut events, 3).body["draft"] = json!(true);
            check(t, &events, false);
            next(&mut events, 3);
            check(t, &events, true);
            // A supplemental binding for this very push does not move it.
            push(&mut events, t.head, 73);
            check(t, &events, true);
        }
    }

    #[test]
    fn an_unknown_push_head_cannot_restore_a_prior_visit() {
        let (t, mut events) = initial();
        push(&mut events, t.head, 72);
        events.last_mut().unwrap().env.about.as_mut().unwrap().head = None;
        next(&mut events, 3);
        push(&mut events, t.head, 71);
        check(t, &events, false);
        push(&mut events, t.head, 73);
        next(&mut events, 3);
        check(t, &events, true);
    }

    #[test]
    fn read_only_excursion_cannot_reinstate_the_old_push() {
        let (t, mut events) = initial();
        next(&mut events, 3).env.about.as_mut().unwrap().head = Some("b".repeat(40));
        next(&mut events, 3);
        check(t, &events, false);
        push(&mut events, t.head, 71);
        check(t, &events, false);
        next(&mut events, 3);
        check(t, &events, false);
    }

    #[test]
    fn only_a_later_push_can_establish_the_return() {
        for read_first in [false, true] {
            let (t, mut events) = initial();
            push(&mut events, &"b".repeat(40), 72);
            let mut open = events.clone();
            next(&mut open, 2).body =
                json!({"kind":"pull-request-opened","whole":true,"files":["src/a"]});
            next(&mut open, 3);
            check(t, &open, false);
            if read_first {
                next(&mut events, 3);
            } else {
                push(&mut events, t.head, 73);
            }
            check(t, &events, false);
            if read_first {
                push(&mut events, t.head, 73);
            } else {
                next(&mut events, 3);
            }
            check(t, &events, true);
        }
    }
}

#[test]
fn task_scope_checks_exact_files_and_directory_boundaries() {
    let scope = ["units/demo/", "contracts/one.json"];
    assert!(
        check_scope(
            &scope,
            &paths(["units/demo/src/lib.rs", "contracts/one.json"])
        )
        .is_ok()
    );
    for path in [
        "units/demo2/x",
        "contracts/one.json.bak",
        "units/demo/../other",
        "units/demo//x",
        "units/demo/x\\y",
    ] {
        assert!(check_scope(&scope, &paths([path])).is_err());
    }
    for invalid in [&[][..], &["/"], &["units//"], &["units/demo/", "../"]] {
        assert!(check_scope(invalid, &paths([])).is_err());
    }
}

#[test]
fn question_label_defaults_and_replacements_apply_to_both_subjects() {
    for task in [true, false] {
        let assess = |configured: Option<&str>, name: &str| {
            let mut names = labels(&["risk:ordinary".into()], &["tier-2".into()]);
            let subject = if task {
                &mut names.issue
            } else {
                &mut names.pr
            };
            subject.current.push(name.into());
            let mut value = json!({"tier3_paths":[]});
            if let Some(config) = configured {
                value["owner_question_labels"] = serde_json::from_str(config).unwrap();
            }
            let gate: Gate = serde_json::from_value(value).unwrap();
            gate.assess(&paths(["docs/a"]), &names)
        };
        assert!(
            assess(None, "Needs-Owner")
                .unwrap_err()
                .to_string()
                .contains("owner-question label")
        );
        assert!(assess(Some("[]"), "needs-owner").is_ok());
        let custom = Some(r#"["decision","Ask-Owner"]"#);
        assert!(assess(custom, "needs-owner").is_ok());
        assert!(assess(custom, "ask-owner").is_err());
    }
}
