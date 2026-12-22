use super::*;

fn chain(events: &[Message]) -> Result<Writers, String> {
    Writers::chain(&target(), events, |h| h == BASE)
}

fn turns() -> (Message, Message, Message) {
    let start = evt!("bridge/evt.bridge.turn.v2.examples/ok/started", 1);
    let mut stationary = evt!("bridge/evt.bridge.turn.v2.examples/ok/ended", 2);
    stationary.body["end_head"] = json!(BASE);
    let mut next = writer();
    next.place.seq = 3;
    next.env.id = "next".into();
    next.body["id"] = json!("20261219T090000Z-host-a-impl-demo-12-2-1");
    next.body["binding"] = json!(2);
    (start, stationary, next)
}

// The pin-to-implementor handoff in #2658, with the same first writer
// whether the bridge pushed immediately or finished the round on recovery.
#[test]
fn pin_handoff_keeps_the_contributor_and_refuses_contradictory_stamps() {
    let (mut start, mut pin, mut next) = turns();
    for m in [&mut start, &mut pin] {
        m.env.role = Some("pin-updater".into());
        m.body["seat"]["role"] = json!("pin");
        m.body["role"] = json!("pin-updater");
        m.body["family"] = json!(null);
        for key in ["model", "account", "runtime"] {
            m.body.as_object_mut().unwrap().remove(key);
        }
    }
    let mut done = evt!("bridge/evt.bridge.turn.v2.examples/ok/round-end-done", 9);
    start.place.seq = 7;
    pin.place.seq = 8;
    next.place.seq = 10;
    pin.body["end_head"] = done.body["end_head"].clone();
    next.body["start_head"] = done.body["end_head"].clone();
    next.body["from_turn"] = json!(pin.env.id);
    done.body["from_turn"] = json!(pin.env.id);
    for key in ["id", "seat", "family"] {
        done.body[key] = pin.body[key].clone();
    }
    for recovered in [false, true] {
        pin.body["forge_has"] = json!(!recovered);
        let mut valid = vec![start.clone(), pin.clone(), next.clone()];
        if recovered {
            valid.push(done.clone());
        }
        for _ in 0..2 {
            let facts = chain(&valid).unwrap();
            assert_eq!(facts.families, BTreeSet::from(["gpt".into()]));
            assert_eq!(
                facts.seats,
                BTreeSet::from(["worker.pin.demo.12".into(), "worker.impl.demo.12".into()])
            );
            for (i, m) in valid.iter().enumerate().filter(|(_, m)| m.place.seq != 10) {
                let mut bad = valid.clone();
                bad[i].body["account"] = json!("claude-a");
                assert!(chain(&bad).is_err(), "account at {}", m.place.seq);
            }
            for (key, value) in [("role", "implementor"), ("model", "claude-opus-5-5")] {
                let mut bad = valid.clone();
                for m in bad.iter_mut().filter(|m| matches!(m.place.seq, 7 | 8)) {
                    m.body[key] = json!(value);
                    if key == "model" {
                        m.body["family"] = json!("claude");
                    }
                }
                assert!(chain(&bad).is_err(), "{key}");
            }
            valid.reverse();
        }
    }
}

#[test]
fn optional_about_does_not_hide_a_task_or_replace_required_stamps() {
    let (_, mut stationary, next) = turns();
    stationary.env.about = None;
    assert!(
        chain(&[stationary.clone(), next.clone()])
            .unwrap()
            .families
            .contains("claude")
    );
    for key in ["task", "seat"] {
        let mut wrong = stationary.clone();
        wrong.body[key]["issue"] = json!(13);
        assert_eq!(chain(&[wrong, next.clone()]).unwrap_err(), BASE);
    }
    stationary.env.about = next.env.about.clone();
    stationary.env.about.as_mut().unwrap().issue = Some(13);
    assert_eq!(
        chain(&[stationary.clone(), next.clone()]).unwrap_err(),
        BASE
    );
    for key in ["seat", "task", "target"] {
        stationary.body[key]["issue"] = json!(13);
    }
    assert_eq!(chain(&[stationary, next.clone()]), chain(&[next]));
}

#[test]
fn missing_duplicate_and_inconsistent_writer_ends_block_until_repaired() {
    let (start, end, next) = turns();
    assert_eq!(chain(&[start.clone(), next.clone()]).unwrap_err(), BASE);
    let mut inputs = [next, end.clone(), start];
    assert!(chain(&inputs).unwrap().families.contains("claude"));
    let mut duplicate = end;
    duplicate.place.seq = 4;
    duplicate.env.id = "other-end".into();
    let mut extra = inputs.to_vec();
    extra.push(duplicate);
    assert!(chain(&extra).is_err());
    for key in [
        "binding",
        "host",
        "family",
        "model",
        "role",
        "account",
        "start_head",
    ] {
        let mut inconsistent = inputs.clone();
        inconsistent[2].body[key] = match key {
            "binding" => json!(2),
            "start_head" => json!(MAIN),
            _ => json!("other"),
        };
        assert!(chain(&inconsistent).is_err(), "{key}");
    }
    inputs[2].body["from_turn"] = json!("missing");
    assert!(chain(&inputs).is_err());
}

#[test]
fn conflicting_implementor_stamps_fail_in_either_delivery_order() {
    let (mut start, mut end, _) = turns();
    end.body["end_head"] = json!(HEAD);
    for m in [&mut start, &mut end] {
        m.env.seat = None;
        m.env.role = None;
        m.body["family"] = json!("gpt");
        m.body["model"] = json!("model-a");
        m.body["runtime"] = json!("codex");
        m.body["account"] = json!("codex-a");
    }
    let check_orders = |mut events: Vec<Message>, valid: bool| {
        for _ in 0..2 {
            assert!(
                events
                    .iter()
                    .all(|m| crate::schema::accepts("evt.bridge.turn.v2", &m.body))
            );
            assert_eq!(chain(&events).is_ok(), valid);
            events.reverse();
        }
    };
    check_orders(vec![start.clone(), end.clone()], true);
    let check_envelope = |events: Vec<Message>| {
        for i in 0..events.len() {
            let mut stamped = events.clone();
            let m = &mut stamped[i];
            m.env.seat_parts = Some(serde_json::from_value(m.body["seat"].clone()).unwrap());
            m.env.role = Some("implementor".into());
            m.env.account = Some("codex-a".into());
            m.env.model = Some("model-a".into());
            m.env.check().unwrap();
            check_orders(stamped.clone(), true);
            for change in [
                |m: &mut Message| m.env.role = Some("reviewer".into()),
                |m: &mut Message| m.env.account = Some("codex-b".into()),
                |m: &mut Message| m.env.model = Some("model-b".into()),
                |m: &mut Message| {
                    m.env.account = Some("codex-b".into());
                    m.env.model = Some("model-b".into());
                },
            ] {
                let mut bad = stamped.clone();
                change(&mut bad[i]);
                bad[i].env.check().unwrap();
                check_orders(bad, false);
            }
        }
    };
    check_envelope(vec![start.clone(), end.clone()]);
    for mutate in [
        |m: &mut Message| m.body["account"] = json!("codex-b"),
        |m: &mut Message| {
            m.body.as_object_mut().unwrap().remove("account");
        },
        |m: &mut Message| m.body["runtime"] = json!("claude"),
        |m: &mut Message| m.body["started_at"] = json!("20261219T083001Z"),
        |m: &mut Message| {
            m.env.seat_parts =
                Some(serde_json::from_value(pin_writer().body["seat"].clone()).unwrap());
            m.env.role = Some("pin-updater".into());
        },
    ] {
        let mut bad = end.clone();
        mutate(&mut bad);
        check_orders(vec![start.clone(), bad], false);
    }
    let mut wrong_role = vec![start.clone(), end.clone()];
    for m in &mut wrong_role {
        m.body["role"] = json!("reviewer");
    }
    check_orders(wrong_role, false);
    for original in [&start, &end] {
        let mut replay = original.clone();
        replay.place.seq = 3;
        if replay.body["phase"] == "started" {
            replay.env.id = "second-start".into();
        } else {
            replay.env.sender = "bridge.host-b".into();
        }
        check_orders(vec![start.clone(), end.clone(), replay.clone()], true);
        replay.body["account"] = json!("codex-b");
        check_orders(vec![start.clone(), end.clone(), replay], false);
    }
    end.body["forge_has"] = json!(false);
    let mut done = evt!("bridge/evt.bridge.turn.v2.examples/ok/round-end-done", 3);
    done.body["from_turn"] = json!(end.env.id);
    for key in ["id", "family", "end_head"] {
        done.body[key] = end.body[key].clone();
    }
    check_orders(vec![start.clone(), end.clone(), done.clone()], true);
    check_envelope(vec![start.clone(), end.clone(), done.clone()]);
    let mut other = done.clone();
    other.env.id = "second-completion".into();
    other.place.seq = 4;
    check_orders(vec![start, end, done, other], false);
}

#[test]
fn predecessor_names_an_end_at_the_start_head_and_cannot_cycle() {
    let (_, mut end, mut next) = turns();
    next.body["from_turn"] = json!(end.env.id);
    assert_eq!(chain(&[next.clone()]).unwrap_err(), BASE);
    assert!(chain(&[next.clone(), end.clone()]).is_ok());
    end.body["from_turn"] = json!(next.env.id);
    assert!(chain(&[next.clone(), end.clone()]).is_err());
    end.body["from_turn"] = json!(end.env.id);
    assert!(chain(&[next.clone(), end.clone()]).is_err());
    let mut middle = end.clone();
    middle.env.id = "middle".into();
    middle.place.seq = 4;
    middle.body["id"] = json!("20261219T085000Z-host-a-impl-demo-12-1-2");
    end.body["from_turn"] = json!(middle.env.id);
    assert!(chain(&[next, end, middle]).is_err());
}

#[test]
fn zero_cannot_join_two_writers_even_with_a_named_predecessor() {
    let (_, mut end, mut next) = turns();
    next.body["from_turn"] = json!(end.env.id);
    for mid in [MAIN, &"0".repeat(40)] {
        end.body["end_head"] = json!(mid);
        next.body["start_head"] = json!(mid);
        assert_eq!(chain(&[next.clone(), end.clone()]).is_ok(), mid == MAIN);
    }
}

#[test]
fn zero_cannot_replace_the_head_committed_by_an_owed_round_end() {
    let mut failed = evt!(
        "bridge/evt.bridge.turn.v2.examples/ok/failed-round-end-owed",
        1
    );
    failed.body["start_head"] = json!(BASE);
    failed.body.as_object_mut().unwrap().remove("end_head");
    let mut done = evt!("bridge/evt.bridge.turn.v2.examples/ok/round-end-done", 2);
    let mut next = writer();
    next.place.seq = 3;
    next.body["from_turn"] = json!(failed.env.id);
    next.body["start_head"] = done.body["end_head"].clone();
    assert!(chain(&[next.clone(), done.clone(), failed.clone()]).is_ok());
    done.body["end_head"] = json!("0".repeat(40));
    next.body["start_head"] = done.body["end_head"].clone();
    assert!(chain(&[next, done, failed]).is_err());
}

#[test]
fn zero_cannot_be_a_carried_root() {
    let (mut start, mut end, _) = turns();
    start.body["wrote"] = json!(["gemini"]);
    end.body["end_head"] = json!(HEAD);
    for root in [MAIN, &"0".repeat(40)] {
        start.body["carried"] = json!(root);
        start.body["start_head"] = json!(root);
        end.body["start_head"] = json!(root);
        assert_eq!(chain(&[end.clone(), start.clone()]).is_ok(), root == MAIN);
    }
}

#[test]
fn a_second_id_cannot_upgrade_the_answer_to_a_checkout() {
    let mut astra = sol_or_astra(53, true, "test-final");
    astra.body.as_object_mut().unwrap().remove("receipt_effort");
    let mut replay = astra.clone();
    replay.place.seq = 54;
    replay.env.id = "second-answer".into();
    let mut events = [
        replay,
        astra,
        sol_or_astra(41, false, "test-first"),
        writer(),
    ];
    let assess = |events: &[Message]| {
        Checked::check(
            target(),
            &[],
            events,
            |s| s == BASE,
            |_| unreachable!(),
            |_, _| false,
        )
    };
    let original = assess(&events).unwrap();
    assert_eq!(original.receipts.len(), 2);
    assert_eq!(original.receipts[1].seq, 53);
    let revoked = Checked::check(
        target(),
        &[],
        &events,
        |s| s == BASE,
        |_| unreachable!(),
        |_, seq| seq <= 53,
    )
    .unwrap();
    assert!(revoked.receipts.is_empty());
    let doc = policy(1, DEC14);
    assert!(!judge(Ok(&doc), &original.change, &original.receipts).holds());
    events[0].body["receipt_effort"] = json!("high");
    assert!(assess(&events).err().unwrap().contains("checkout 53"));
    events[0].body["receipt_checkout"]["request"] = json!(54);
    let fresh = assess(&events).unwrap();
    assert!(judge(Ok(&doc), &fresh.change, &fresh.receipts).holds());
}

#[test]
fn a_bad_stamp_cannot_claim_a_checkout_or_move_a_replayed_finding() {
    let mut finding = sol_or_astra(53, true, "test-final");
    finding.env.model = Some("different".into());
    finding.body["verdict"] = json!("findings");
    finding.body["findings"] = json!([{"rule":"PC-10"}]);
    // The bridge reported a finding, but the stamp cannot establish
    // ownership of the checkout used by a later independent reviewer.
    finding.body["receipt_checkout"]["request"] = json!(61);
    let neon = review(61, false, MAIN);
    let mut copy = finding.clone();
    copy.place.seq = 65;
    copy.env.id = "finding-republished".into();
    let mut events = [copy, neon, finding, writer()];
    let facts = check(&events, false);
    assert_eq!(facts.change.last_finding, Fact::Known(Some(53)));
    assert_eq!(facts.receipts.len(), 2);
    assert!(facts.receipts[0].seat.is_empty());
    assert!(matches!(facts.receipts[0].effort, Fact::Unknown(_)));
    let doc = policy(1, DEC14);
    let result = judge(Ok(&doc), &facts.change, &facts.receipts);
    assert!(result.holds(), "{result}");

    let revoked = Checked::check(
        target(),
        &[],
        &events,
        |s| s == BASE,
        |_| unreachable!(),
        |_, seq| seq <= 53,
    )
    .unwrap();
    assert_eq!(revoked.change.last_finding, Fact::Known(None));
    assert!(judge(Ok(&doc), &revoked.change, &revoked.receipts).holds());

    // The same untrusted request number does not erase a distinct finding.
    events[0].body["findings"] = json!([{"rule":"PC-11"}]);
    let later = check(&events, false);
    assert_eq!(later.change.last_finding, Fact::Known(Some(65)));
    assert!(!judge(Ok(&doc), &later.change, &later.receipts).holds());
}

#[test]
fn fresh_sol_and_astra_survive_exact_copies_but_not_a_new_finding() {
    let doc = policy(1, DEC14);
    let mut issue = evt!("forge/evt.forge.issue.v1.examples/ok/labelled", 20);
    issue.env.about.as_mut().unwrap().repo = Some("demo".into());
    issue.body["number"] = json!(12);
    for defect in ["reviewer", "identity", "model", "checkout"] {
        let mut finding = sol_or_astra(53, true, "test-final");
        finding.body["verdict"] = json!("findings");
        finding.body["findings"] = json!([{"rule":"PC-10"}]);
        match defect {
            "reviewer" => finding.body["reviewer"]["role"] = json!("review"),
            "identity" => finding.body["receipt_identity"][1] = json!("other"),
            "model" => finding.env.model = Some("other".into()),
            _ => finding.body["receipt_checkout"]["main"] = json!(BASE),
        }
        let first = sol_or_astra(41, false, "test-first");
        let mut replay = first.clone();
        replay.place.seq = 60;
        let mut copy = replay.clone();
        copy.place.seq = 61;
        copy.env.id = "another-sol-id".into();
        let mut again = finding.clone();
        again.place.seq = 64;
        again.env.id = "another-finding-id".into();
        let mut events = [
            again,
            sol_or_astra(63, true, "test-final"),
            sol_or_astra(62, false, "test-first"),
            copy,
            replay,
            finding,
            first,
            issue.clone(),
            writer(),
        ];
        for revoke in [false, true] {
            let facts = Checked::check(
                target(),
                &[],
                &events,
                |s| s == BASE,
                |_| unreachable!(),
                |_, seq| revoke && seq <= 53,
            )
            .unwrap();
            assert_eq!(
                facts.change.last_finding,
                Fact::Known((!revoke).then_some(53))
            );
            let result = judge(Ok(&doc), &facts.change, &facts.receipts);
            let Outcome::Holds { stages, .. } = &result.outcome else {
                panic!("{defect} {result}")
            };
            assert_eq!(stages.iter().map(|s| s.seq).collect::<Vec<_>>(), [62, 63]);
        }
        events[0].body["evidence"] = json!("another issue");
        let facts = check(&events, false);
        assert_eq!(facts.change.last_finding, Fact::Known(Some(64)));
        assert!(!judge(Ok(&doc), &facts.change, &facts.receipts).holds());
    }
}

#[test]
fn refused_finding_keeps_its_original_cutoff_for_a_replayed_sol() {
    for bad_stamp in [false, true] {
        let sol = sol_or_astra(41, false, "test-first");
        let mut replay = sol.clone();
        replay.place.seq = 60;
        replay.env.id = "later-sol".into();
        let mut finding = sol_or_astra(53, true, if bad_stamp { "test-final" } else { "gpt" });
        finding.env.sender = "bridge.host-b".into();
        finding.body["verdict"] = json!("findings");
        finding.body["findings"] = json!([{"rule":"PC-10"}]);
        if bad_stamp {
            finding.env.model = Some("other".into());
        }
        let events = [replay, finding, sol, writer()];
        let facts = check(&events, false);
        assert_eq!(facts.change.last_finding, Fact::Known(Some(53)));
        let refused = matches!(facts.receipts[1].proof, ProofFact::Refused(_));
        assert_eq!(refused, bad_stamp);
        let doc = policy(1, DEC14);
        let result = judge(Ok(&doc), &facts.change, &facts.receipts);
        assert!(
            matches!(result.outcome, Outcome::Stage { ref stage, .. } if stage == "first"),
            "{result}"
        );
        let revoked = Checked::check(
            target(),
            &[],
            &events,
            |s| s == BASE,
            |_| unreachable!(),
            |sender, seq| sender == "bridge.host-b" && seq <= 53,
        )
        .unwrap();
        let result = judge(Ok(&doc), &revoked.change, &revoked.receipts);
        assert!(
            matches!(result.outcome, Outcome::Stage { ref stage, .. } if stage == "final"),
            "{result}"
        );
    }
}
