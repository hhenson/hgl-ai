//! Writer evidence must survive restarts, handoffs and reordered delivery.
use super::*;

#[tokio::test]
async fn a_restart_can_leave_unchanged_turns_behind() {
    const OLDER_MAIN: &str = "4f1c0b9a7e2d5c3b8a6f0e1d2c3b4a5968778695";
    const ABANDONED_BASE: &str = "8d2f3a4b5c6d7e8f90112233445566778899aabb";
    for (case, carried, turns, expected, set_aside) in [
        (
            "one unchanged turn",
            false,
            &[(OLDER_MAIN, Some(OLDER_MAIN)), (MAIN, Some(HEAD))][..],
            Ok(()),
            false,
        ),
        (
            "two unchanged turns",
            false,
            &[
                (OLDER_MAIN, Some(OLDER_MAIN)),
                (NEXT, Some(NEXT)),
                (MAIN, Some(HEAD)),
            ],
            Ok(()),
            false,
        ),
        (
            "unchanged turn in the middle",
            false,
            &[(MAIN, Some(NEXT)), (NEXT, Some(NEXT)), (NEXT, Some(HEAD))],
            Ok(()),
            false,
        ),
        (
            "disconnected change",
            false,
            &[(OLDER_MAIN, Some(NEXT)), (MAIN, Some(HEAD))],
            Err(format!("gap in writer chain to {HEAD}: {NEXT}")),
            false,
        ),
        (
            "unchanged carried turn",
            true,
            &[(OLDER_MAIN, Some(OLDER_MAIN)), (MAIN, Some(HEAD))],
            Ok(()),
            false,
        ),
        (
            "disconnected carried change",
            true,
            &[(OLDER_MAIN, Some(NEXT)), (MAIN, Some(HEAD))],
            Err(format!("gap in writer chain to {HEAD}: {NEXT}")),
            false,
        ),
        (
            "unchanged carried turn with a line set aside",
            true,
            &[
                (OLDER_MAIN, Some(OLDER_MAIN)),
                (ABANDONED_BASE, Some(NEXT)),
                (MAIN, Some(HEAD)),
            ],
            Err(format!("gap in writer chain to {HEAD}: {NEXT}")),
            true,
        ),
        (
            "missing end",
            false,
            &[(OLDER_MAIN, None), (MAIN, Some(HEAD))],
            Err("missing writer end".into()),
            false,
        ),
    ] {
        let (p, unit, ctx) = setup_unopened(14, false, Some(MAIN), None).await;
        let answering = p.answer_requests(&unit).await;
        implementor(&p, 12).await;
        for (index, &(start, end)) in turns.iter().enumerate() {
            let place = 10 + 2 * index as u64;
            let id = format!("20261219T083000Z-restart-{index}");
            let mut started = event("bridge/evt.bridge.turn.v2.examples/ok/started", place);
            started.body["id"] = json!(id);
            started.body["start_head"] = json!(start);
            started.body["model"] = json!("model-a");
            started.body["family"] = json!("gpt");
            if carried && index == 0 {
                started.body["carried"] = json!(start);
                started.body["wrote"] = json!(["previous"]);
            }
            play(&ctx, &started).await;
            if let Some(end) = end {
                let mut ended = writer(place + 1);
                ended.body["id"] = started.body["id"].clone();
                ended.body["start_head"] = json!(start);
                ended.body["end_head"] = json!(end);
                ended.body["family"] = json!("gpt");
                play(&ctx, &ended).await;
            }
        }
        play(&ctx, &pr(20, "opened-with-files", HEAD, Some(12))).await;
        play(&ctx, &pr(21, "read", HEAD, Some(12))).await;
        play(&ctx, &ready(22, HEAD, Some(40))).await;

        let choice = one(&ctx).await.choice;
        if let Ok(candidate) = &choice {
            let mut writers = std::collections::BTreeSet::from(["gpt".into()]);
            if carried {
                writers.insert("previous".into());
            }
            assert_eq!(candidate.writers, writers, "{case}");
        }
        assert_eq!(choice.map(|_| ()), expected, "{case}");
        assert_eq!(asks(&p).len(), usize::from(expected.is_ok()), "{case}");
        if set_aside {
            let request = ask_again::step("set-aside-writers", |body| {
                body["value"]["set_aside"] = json!(NEXT);
            });
            let outcome = ask_again::take(&landing::lands(), &ctx, &request).await;
            assert_eq!(
                crate::step::set_aside(outcome),
                [format!("detached writer line at {NEXT}")]
            );
            let choice = one(&ctx).await.choice.unwrap();
            assert_eq!(choice.writers, ["gpt".into(), "previous".into()].into());
            assert_eq!(asks(&p).len(), 1);
        }
        assert!(answering.findings().is_empty());
    }
}

fn pin_handoff(case: &str, stationary: bool) -> Vec<Message> {
    let mut start = event("bridge/evt.bridge.turn.v2.examples/ok/started", 7);
    start.env.seat = None;
    start.env.role = None;
    let mut end = writer(8);
    for m in [&mut start, &mut end] {
        m.body["id"] = json!("20261219T083000Z-pin");
        m.body["seat"]["role"] = json!("pin");
        m.body["role"] = json!("pin-updater");
        m.body["family"] = Value::Null;
        for field in ["model", "account", "runtime"] {
            m.body.as_object_mut().unwrap().remove(field);
        }
        if stationary {
            m.body["start_head"] = json!(HEAD);
        }
    }
    let mut implementation = writer(10);
    implementation.body["family"] = json!("gpt");
    if !stationary {
        end.body["end_head"] = json!(NEXT);
        implementation.body["start_head"] = json!(NEXT);
        implementation.body["from_turn"] = json!(end.env.id);
    }
    let mut done = event("bridge/evt.bridge.turn.v2.examples/ok/round-end-done", 9);
    for field in ["id", "family", "seat", "end_head"] {
        done.body[field] = end.body[field].clone();
    }
    done.body["from_turn"] = json!(end.env.id);
    match case {
        "start-account" => start.body["account"] = json!("claude-a"),
        "end-account" => end.body["account"] = json!("claude-a"),
        "envelope" => {
            end.env.model = Some("model-a".into());
            end.env.account = Some("claude-a".into());
        }
        "model-family" => {
            for m in [&mut start, &mut end] {
                m.body["model"] = json!("model-a");
                m.body["family"] = json!("gpt");
            }
        }
        "role" => {
            for m in [&mut start, &mut end] {
                m.body["role"] = json!("implementor");
            }
        }
        "recovered" | "done-account" => {
            end.body["forge_has"] = json!(false);
            if case == "done-account" {
                done.body["account"] = json!("claude-a");
            }
        }
        "direct" => (),
        _ => unreachable!(),
    }
    let mut turns = vec![start, end];
    if matches!(case, "recovered" | "done-account") {
        turns.push(done);
    }
    turns.push(implementation);
    turns
}

#[tokio::test]
async fn a_pin_handoff_requires_a_host_only_pin_updater() {
    for case in [
        "direct",
        "recovered",
        "start-account",
        "end-account",
        "done-account",
        "envelope",
        "model-family",
        "role",
    ] {
        for stationary in [false, true] {
            for reverse in [false, true] {
                let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
                let answering = p.answer_requests(&unit).await;
                let mut turns = pin_handoff(case, stationary);
                if reverse {
                    turns.reverse();
                }
                for m in &turns {
                    play(&ctx, m).await;
                }
                play(&ctx, &ready(11, HEAD, Some(40))).await;
                play(&ctx, &changed(12)).await;
                let valid = matches!(case, "direct" | "recovered");
                let choice = one(&ctx).await.choice;
                assert_eq!(
                    choice.is_ok(),
                    valid,
                    "{case} {stationary} {reverse}: {choice:?}"
                );
                if let Ok(c) = choice {
                    assert_eq!(c.writers, ["gpt".into()].into());
                }
                assert_eq!(asks(&p).len(), usize::from(valid), "{case}");
                assert!(answering.findings().is_empty());
            }
        }
    }
}

#[tokio::test]
async fn a_zero_head_even_outside_the_selected_link_survives_recovery_as_a_conflict() {
    for (index, field) in [
        (0, "end_head"),
        (2, "start_head"),
        (2, "carried"),
        (3, "carried"),
    ] {
        let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
        let answering = p.answer_requests(&unit).await;
        let turns = pin_handoff("recovered", false);
        let mut bad = turns[index].clone();
        bad.body[field] = json!("0".repeat(40));
        for (i, turn) in turns.iter().enumerate().rev() {
            play(&ctx, if index == i { &bad } else { turn }).await;
        }
        play(&ctx, &ready(11, HEAD, Some(40))).await;
        assert!(asks(&p).is_empty(), "{index} {field}");
        play(&ctx, &turns[index]).await;
        play(&ctx, &changed(12)).await;
        assert!(
            one(&ctx).await.choice.unwrap_err().contains("conflict"),
            "{index} {field}"
        );
        assert!(asks(&p).is_empty());
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn slice_two_pool_and_archive_recover_the_first_worker_from_retained_starts() {
    for archive in [false, true] {
        let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
        let answering = p.answer_requests(&unit).await;
        let mut first = event("bridge/evt.bridge.turn.v2.examples/ok/started", 7);
        first.body["model"] = json!("model-a");
        first.body["family"] = json!("gpt");
        first.body["carried"] = first.body["start_head"].clone();
        first.body["wrote"] = json!(["previous"]);
        first.env.id = first.body["id"].as_str().unwrap().to_owned();
        let mut end = writer(8);
        end.body["family"] = json!("gpt");
        let mut next = first.clone();
        next.env.id = "20261219T080000Z-other".into();
        next.body["id"] = json!(next.env.id);
        next.body["start_head"] = json!(HEAD);
        next.body.as_object_mut().unwrap().remove("carried");
        next.body.as_object_mut().unwrap().remove("wrote");
        let mut last = end.clone();
        last.env.id = "other-end".into();
        last.body["id"] = next.body["id"].clone();
        last.body["start_head"] = json!(HEAD);
        if archive {
            first.env.id = "separate-start-event".into();
        }
        for turn in [&mut first, &mut end, &mut next, &mut last] {
            inject(&p, turn);
        }
        for turn in [&last, &next, &end, &first] {
            play(&ctx, turn).await;
        }
        let key = if archive {
            labels(&p, &ctx, 20, "demo", 13, "ordinary").await;
            "doc.coordinator.task.demo.12"
        } else {
            "doc.coordinator.pool"
        };
        revise(&p, "coordinator", key, |doc| {
            let row = doc["row"].as_object_mut().unwrap();
            row.remove("proofs");
            row.remove("routing");
            let writers = row.get_mut("review").unwrap()["writers"]
                .as_object_mut()
                .unwrap();
            assert!(writers.remove("first_worker").is_some());
            assert!(writers.remove("originals").is_some());
            for table in ["starts", "ends"] {
                for link in writers[table].as_object_mut().unwrap().values_mut() {
                    for field in ["account", "runtime", "started_at"] {
                        assert!(link.as_object_mut().unwrap().remove(field).is_some());
                    }
                }
            }
        })
        .await;
        if !archive {
            let rows = [&first, &next]
                .map(|m| json!({"place":m.place.seq,"id":m.env.id,"kind":m.env.kind}));
            let doc = json!({
                "repo":"demo","issue":12,"rows":rows,"folded":{"id":"event-21","place":21}
            });
            p.connect("state")
                .doc_create("doc.state.timeline.demo.12", doc)
                .await
                .unwrap();
        }
        // The first load after the upgrade publishes the task's migration
        // decision. Ready parks until state has folded through it.
        upgrade(&p, 21);
        play(&ctx, &ready(21, HEAD, Some(40))).await;
        assert!(asks(&p).is_empty());
        if archive {
            // Only the later start can be fetched by its turn ID. A partial
            // ordering cannot prove the root. Restore the separate EVT index
            // after rotating back to the archive.
            labels(&p, &ctx, 22, "demo", 13, "ordinary").await;
            let rows = [&first, &next]
                .map(|m| json!({"place":m.place.seq,"id":m.env.id,"kind":m.env.kind}));
            let doc = json!({
                "repo":"demo","issue":12,"rows":rows,"folded":{"id":"event-22","place":22}
            });
            p.connect("state")
                .doc_create("doc.state.timeline.demo.12", doc)
                .await
                .unwrap();
        }
        caught_up(&p, 22).await;
        assert!(one(&ctx).await.choice.is_ok());
        assert!(asks(&p).is_empty());
        // Catch-up alone wakes the row, with no rules event.
        wake(&p, &ctx).await;
        let c = one(&ctx).await.choice.unwrap();
        assert_eq!(c.writers, ["gpt".into(), "previous".into()].into());
        assert_eq!(asks(&p).len(), 1);
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn paired_implementor_stamps_must_agree_in_either_order_after_reload() {
    for defect in [
        "none",
        "account",
        "omitted",
        "runtime",
        "started_at",
        "role",
        "reviewer",
        "seat",
    ] {
        for reverse in [false, true] {
            let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
            let answering = p.answer_requests(&unit).await;
            let mut start = event("bridge/evt.bridge.turn.v2.examples/ok/started", 7);
            start.body["model"] = json!("model-a");
            start.body["family"] = json!("gpt");
            start.body["carried"] = start.body["start_head"].clone();
            start.body["wrote"] = json!(["previous"]);
            let mut end = writer(8);
            end.body["family"] = json!("gpt");
            match defect {
                "account" => end.body["account"] = json!("claude-b"),
                "omitted" => {
                    end.body.as_object_mut().unwrap().remove("account");
                }
                "runtime" => end.body["runtime"] = json!("codex"),
                "started_at" => end.body["started_at"] = json!("20261219T083001Z"),
                "role" | "reviewer" => {
                    let role = if defect == "role" {
                        "pin-updater"
                    } else {
                        "reviewer"
                    };
                    start.body["role"] = json!(role);
                    end.body["role"] = json!(role);
                }
                "seat" => {
                    end.env.seat = None;
                    end.env.role = Some("implementor".into());
                    end.env.seat_parts = Some(
                        Seat::Worker {
                            role: "impl".into(),
                            repo: "demo".into(),
                            issue: 13,
                        }
                        .into(),
                    );
                }
                _ => (),
            }
            if reverse {
                std::mem::swap(&mut start, &mut end);
            }
            play(&ctx, &start).await;
            play(&ctx, &end).await;
            play(&ctx, &ready(9, HEAD, Some(40))).await;
            labels(&p, &ctx, 10, "demo", 13, "ordinary").await;
            play(&ctx, &changed(11)).await;
            let choice = one(&ctx).await.choice;
            assert_eq!(
                choice.is_ok(),
                defect == "none",
                "{defect} {reverse}: {choice:?}"
            );
            assert_eq!(asks(&p).len(), usize::from(defect == "none"));
            assert!(answering.findings().is_empty());
        }
    }
}

#[tokio::test]
async fn writer_envelopes_match_the_owing_turn_after_reload() {
    for index in 0..3 {
        for stamp in ["matching", "role", "account", "model"] {
            for (reverse, legacy, archive) in [
                (false, false, true),
                (true, false, true),
                (false, true, false),
                (false, true, true),
            ] {
                let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
                let answering = p.answer_requests(&unit).await;
                let mut turns = replayed_writer("done-exact");
                turns.pop();
                let unstamped = turns.clone();
                let m = &mut turns[index];
                m.env.seat_parts = Some(serde_json::from_value(m.body["seat"].clone()).unwrap());
                m.env.role = Some("implementor".into());
                m.env.account = Some("claude-a".into());
                m.env.model = Some("model-a".into());
                match stamp {
                    "role" => m.env.role = Some("reviewer".into()),
                    "account" => m.env.account = Some("claude-b".into()),
                    "model" => m.env.model = Some("model-b".into()),
                    _ => (),
                }
                m.env.check().unwrap();
                if legacy {
                    // Slice 2 kept only the bodies. Recover the envelopes from EVT.
                    for m in &unstamped {
                        play(&ctx, m).await;
                    }
                    slice_two(&p, &ctx, archive).await;
                    for m in &mut turns {
                        inject(&p, m);
                    }
                    turn_timeline(&p, &turns.iter().collect::<Vec<_>>(), 30).await;
                } else {
                    if reverse {
                        turns.reverse();
                    }
                    for m in &turns {
                        play(&ctx, m).await;
                    }
                    labels(&p, &ctx, 20, "demo", 13, "ordinary").await;
                }
                play(&ctx, &ready(30, HEAD, Some(40))).await;
                if legacy {
                    caught_up(&p, 30).await;
                    wake(&p, &ctx).await;
                }
                let valid = stamp == "matching";
                let choice = one(&ctx).await.choice;
                assert_eq!(
                    choice.is_ok(),
                    valid,
                    "{index} {stamp} {reverse} {legacy} {archive}: {choice:?}"
                );
                assert_eq!(asks(&p).len(), usize::from(valid));
                assert!(answering.findings().is_empty());
            }
        }
    }
}

fn replayed_writer(case: &str) -> Vec<Message> {
    let mut start = event("bridge/evt.bridge.turn.v2.examples/ok/started", 7);
    start.env.seat = None;
    start.env.role = None;
    start.body["model"] = json!("model-a");
    start.body["family"] = json!("gpt");
    let mut end = writer(8);
    end.body["family"] = json!("gpt");
    let mut turns = vec![start, end];
    let mut copy = if case.starts_with("done") {
        turns[1].body["forge_has"] = json!(false);
        let mut done = event("bridge/evt.bridge.turn.v2.examples/ok/round-end-done", 9);
        for key in ["id", "family", "seat", "end_head"] {
            done.body[key] = turns[1].body[key].clone();
        }
        done.body["from_turn"] = json!(turns[1].env.id);
        turns.push(done.clone());
        done
    } else {
        turns[usize::from(!case.starts_with("start"))].clone()
    };
    copy.place.seq = 10;
    match case {
        "start-note" | "start-account" | "start-same-body" => {
            copy.env.id = "other-start".into();
            if case == "start-note" {
                copy.body["notes"][0]["id"] = json!("another-note");
            } else if case == "start-account" {
                copy.body["account"] = json!("claude-b");
            }
        }
        "start-sender" | "end-takeover" | "done-takeover" => {
            copy.env.sender = "bridge.host-b".into()
        }
        "end-v3" | "done-v3" => copy.env.v = 3,
        "end-duration" => copy.body["duration_ms"] = json!(1234),
        "end-envelope" => copy.env.about.as_mut().unwrap().step = Some("changed".into()),
        "end-account" => copy.body["account"] = json!("claude-b"),
        "done-extra" => copy.env.id = "another-completion".into(),
        "end-exact" | "done-exact" => (),
        // The same ID again with another body, at its own place.
        "done-same-id" => copy.body["family"] = json!("claude"),
        _ => unreachable!(),
    }
    turns.push(copy);
    turns
}

#[tokio::test]
async fn replay_compares_the_full_writer_event_and_one_completion_per_owing_end() {
    for (case, valid) in [
        ("start-note", false),
        ("start-account", false),
        ("start-sender", false),
        ("start-same-body", true),
        ("end-account", false),
        ("end-duration", false),
        ("end-envelope", false),
        ("end-exact", true),
        ("end-takeover", true),
        ("done-extra", false),
        ("done-exact", true),
        ("done-takeover", true),
        ("end-v3", true),
        ("done-v3", true),
    ] {
        for reverse in [false, true] {
            let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
            let answering = p.answer_requests(&unit).await;
            let mut turns = replayed_writer(case);
            if reverse {
                turns.reverse();
            }
            for m in &turns {
                play(&ctx, m).await;
            }
            play(&ctx, &ready(11, HEAD, Some(40))).await;
            labels(&p, &ctx, 12, "demo", 13, "ordinary").await;
            play(&ctx, &changed(13)).await;
            let choice = one(&ctx).await.choice;
            assert_eq!(choice.is_ok(), valid, "{case} {reverse}: {choice:?}");
            assert_eq!(asks(&p).len(), usize::from(valid), "{case} {reverse}");
            assert!(answering.findings().is_empty());
        }
    }
}

#[tokio::test]
async fn an_indexed_decided_end_can_change_publisher_but_not_content() {
    for (case, valid) in [
        ("end-takeover", true),
        ("done-takeover", true),
        ("end-v3", true),
        ("done-v3", true),
        ("end-duration", false),
        ("end-envelope", false),
    ] {
        let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
        let answering = p.answer_requests(&unit).await;
        let mut turns = replayed_writer(case);
        let mut copy = turns.pop().unwrap();
        for m in &mut turns {
            inject(&p, m);
        }
        copy.place.seq = turns.last().unwrap().place.seq + 1;
        // Deliver the replay before the retained original.
        play(&ctx, &copy).await;
        for m in &turns {
            play(&ctx, m).await;
        }
        play(&ctx, &ready(30, HEAD, Some(40))).await;
        assert_eq!(one(&ctx).await.choice.is_ok(), valid, "{case}");
        assert_eq!(asks(&p).len(), usize::from(valid), "{case}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn old_rows_recover_full_start_and_completion_identity_from_the_timeline() {
    for (case, valid) in [
        ("start-note", false),
        ("done-extra", false),
        ("done-takeover", true),
    ] {
        let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
        let answering = p.answer_requests(&unit).await;
        let mut turns = replayed_writer(case);
        let mut copy = turns.pop().unwrap();
        for m in &mut turns {
            inject(&p, m);
            play(&ctx, m).await;
        }
        let rows: Vec<_> = turns
            .iter()
            .map(|m| json!({"place":m.place.seq,"id":m.env.id,"kind":m.env.kind}))
            .collect();
        let last = turns.last().unwrap();
        let doc =
            json!({"repo":"demo","issue":12,"rows":rows,"folded":{"id":"event-30","place":30}});
        p.connect("state")
            .doc_create("doc.state.timeline.demo.12", doc)
            .await
            .unwrap();
        revise(&p, "coordinator", "doc.coordinator.pool", |doc| {
            let writers = doc["row"]["review"]["writers"].as_object_mut().unwrap();
            assert!(writers.remove("originals").is_some());
        })
        .await;
        copy.place.seq = last.place.seq + 1;
        play(&ctx, &copy).await;
        play(&ctx, &ready(30, HEAD, Some(40))).await;
        assert_eq!(one(&ctx).await.choice.is_ok(), valid, "{case}");
        assert_eq!(asks(&p).len(), usize::from(valid), "{case}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_legacy_pin_completion_needs_its_own_valid_retained_event() {
    for archive in [false, true] {
        for defect in ["none", "account", "zero"] {
            let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
            let answering = p.answer_requests(&unit).await;
            let mut turns = pin_handoff("recovered", false);
            for turn in &turns {
                play(&ctx, turn).await;
            }
            let key = if archive {
                labels(&p, &ctx, 12, "demo", 13, "ordinary").await;
                "doc.coordinator.task.demo.12"
            } else {
                "doc.coordinator.pool"
            };
            revise(&p, "coordinator", key, |doc| {
                let writers = doc["row"]["review"]["writers"].as_object_mut().unwrap();
                writers.remove("first_worker");
                writers.remove("originals");
                for table in ["starts", "ends", "done"] {
                    for link in writers[table].as_object_mut().unwrap().values_mut() {
                        for field in ["account", "runtime", "started_at"] {
                            link.as_object_mut().unwrap().remove(field);
                        }
                    }
                }
                if defect == "zero" {
                    writers.get_mut("done").unwrap()["event-8"]["start_head"] =
                        json!("0".repeat(40));
                }
            })
            .await;
            match defect {
                "account" => turns[2].body["account"] = json!("claude-a"),
                "zero" => turns[2].body["start_head"] = json!("0".repeat(40)),
                _ => (),
            }
            // A retained start and end cannot vouch for the separate completion.
            turns[0].env.id = turns[0].body["id"].as_str().unwrap().into();
            for m in &mut turns {
                inject(&p, m);
            }
            upgrade(&p, 20);
            play(&ctx, &ready(20, HEAD, Some(40))).await;
            assert!(asks(&p).is_empty(), "{archive} {defect}");
            let done = &turns[2];
            let doc = json!({"repo":"demo","issue":12,
                "rows":[{"place":done.place.seq,"id":done.env.id,"kind":done.env.kind}],
                "folded":{"id":"event-20","place":20}});
            p.connect("state")
                .doc_create("doc.state.timeline.demo.12", doc)
                .await
                .unwrap();
            caught_up(&p, 20).await;
            wake(&p, &ctx).await;
            let valid = defect == "none";
            assert_eq!(one(&ctx).await.choice.is_ok(), valid, "{archive} {defect}");
            assert_eq!(asks(&p).len(), usize::from(valid));
            assert!(answering.findings().is_empty());
        }
    }
}

// Strip a fold to the slice 2 row shape: no first worker, no original event
// identity and no account, runtime or start time in the links.
async fn slice_two(p: &Player, ctx: &Ctx, archive: bool) {
    let key = if archive {
        labels(p, ctx, 20, "demo", 13, "ordinary").await;
        "doc.coordinator.task.demo.12"
    } else {
        "doc.coordinator.pool"
    };
    revise(p, "coordinator", key, |doc| {
        let writers = doc["row"]["review"]["writers"].as_object_mut().unwrap();
        writers.remove("first_worker");
        writers.remove("originals");
        for table in ["starts", "ends", "done"] {
            for link in writers[table].as_object_mut().unwrap().values_mut() {
                for field in ["account", "runtime", "started_at"] {
                    link.as_object_mut().unwrap().remove(field);
                }
            }
        }
    })
    .await;
    upgrade(p, 30);
}

// The state unit folds the task's later events too, such as its labels and
// Ready, so `through` is the place its timeline has been folded through.
async fn turn_timeline(p: &Player, turns: &[&Message], through: u64) {
    // State indexes an event ID once, at its first place.
    let mut ids = std::collections::BTreeSet::new();
    let rows: Vec<_> = turns
        .iter()
        .filter(|m| ids.insert(&m.env.id))
        .map(|m| json!({"place":m.place.seq,"id":m.env.id,"kind":m.env.kind}))
        .collect();
    let doc = json!({"repo":"demo","issue":12,"rows":rows,
        "folded":{"id":format!("event-{through}"),"place":through}});
    p.connect("state")
        .doc_create("doc.state.timeline.demo.12", doc)
        .await
        .unwrap();
}

#[tokio::test]
async fn slice_two_rows_compare_every_retained_candidate_without_redelivery() {
    for (case, valid) in [
        ("done-extra", false),
        ("start-note", false),
        ("start-same-body", true),
        ("done-exact", true),
        ("done-same-id", false),
    ] {
        for (archive, grow) in [(false, false), (true, false), (false, true), (true, true)] {
            let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
            let answering = p.answer_requests(&unit).await;
            let mut turns = replayed_writer(case);
            for m in &mut turns {
                inject(&p, m);
            }
            // Slice 2 acknowledged the last copy without changing its row.
            for m in &turns[..turns.len() - 1] {
                play(&ctx, m).await;
            }
            slice_two(&p, &ctx, archive).await;
            let all: Vec<_> = turns.iter().collect();
            if grow {
                // Save a recovery from a timeline behind the old row. Ready
                // arrives before the timeline catches up, so nothing routes
                // until it covers the first fold after the upgrade.
                let prefix = &all[..all.len() - 1];
                turn_timeline(&p, prefix, prefix.last().unwrap().place.seq).await;
                labels(&p, &ctx, 25, "demo", 12, "sensitive").await;
                play(&ctx, &ready(30, HEAD, Some(40))).await;
                assert!(asks(&p).is_empty(), "{case} {archive}");
                let last = all.last().unwrap();
                let indexed = prefix.iter().any(|m| m.env.id == last.env.id);
                revise(&p, "state", "doc.state.timeline.demo.12", |doc| {
                    if !indexed {
                        doc["rows"].as_array_mut().unwrap().push(
                            json!({"place":last.place.seq,"id":last.env.id,"kind":last.env.kind}),
                        );
                    }
                })
                .await;
            } else {
                turn_timeline(&p, &all, 30).await;
                play(&ctx, &ready(30, HEAD, Some(40))).await;
            }
            // Nothing routes until state folds the migration decision.
            assert!(asks(&p).is_empty(), "{case} {archive} {grow}");
            caught_up(&p, 30).await;
            wake(&p, &ctx).await;
            let choice = one(&ctx).await.choice;
            assert_eq!(choice.is_ok(), valid, "{case} {archive} {grow}: {choice:?}");
            assert_eq!(
                asks(&p).len(),
                usize::from(valid),
                "{case} {archive} {grow}"
            );
            assert!(answering.findings().is_empty());
        }
    }
}

#[tokio::test]
async fn no_delivered_place_proves_slice_two_coverage() {
    for (case, valid) in [
        ("done-extra", false),
        ("start-note", false),
        ("done-exact", true),
    ] {
        for first in [
            "start-copy",
            "end-copy",
            "ready-below",
            "saved",
            "saved-label",
        ] {
            for archive in [false, true] {
                let name = format!("{case} {first} {archive}");
                let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
                let answering = p.answer_requests(&unit).await;
                let mut turns = replayed_writer(case);
                let mut copy = turns.pop().unwrap();
                // Keep the hub's places clear of the setup's chosen places.
                upgrade(&p, 20);
                for m in &mut turns {
                    inject(&p, m);
                }
                // A place between the retained turns and the copy that
                // slice 2 acknowledged without changing its row.
                let mut gap = changed(0);
                inject(&p, &mut gap);
                // A label slice 2 set aside, above the saved Ready.
                let mut label = changed(0);
                label.env.id = "set-aside-label".into();
                inject(&p, &mut label);
                inject(&p, &mut copy);
                for m in &turns {
                    play(&ctx, m).await;
                }
                let saved = first.starts_with("saved");
                if saved {
                    // Slice 2 folded Ready, and routed it, before the upgrade.
                    play(&ctx, &ready(gap.place.seq, HEAD, Some(40))).await;
                }
                slice_two(&p, &ctx, archive).await;
                let before = asks(&p).len();
                let prefix: Vec<_> = turns.iter().collect();
                turn_timeline(&p, &prefix, prefix.last().unwrap().place.seq).await;
                // The first fold after the upgrade sits below the copy: an
                // exact same-ID redelivery of the start or end, a Ready
                // placed before it, or rules reaching a saved Ready.
                match first {
                    "start-copy" => play(&ctx, &turns[0]).await,
                    "end-copy" => play(&ctx, &turns[1]).await,
                    _ => (),
                }
                match first {
                    "ready-below" => play(&ctx, &ready(gap.place.seq, HEAD, Some(40))).await,
                    "saved" => play(&ctx, &changed(gap.place.seq + 100)).await,
                    "saved-label" => {
                        // State covers through the label but not the copy.
                        revise(&p, "state", "doc.state.timeline.demo.12", |doc| {
                            doc["folded"] = json!({"id":"event-label","place":label.place.seq});
                        })
                        .await;
                        labels(&p, &ctx, label.place.seq, "demo", 12, "sensitive").await;
                    }
                    _ => play(&ctx, &ready(30, HEAD, Some(40))).await,
                }
                assert_eq!(asks(&p).len(), before, "{name}");
                // State folds through the copy and the migration decision.
                revise(&p, "state", "doc.state.timeline.demo.12", |doc| {
                    doc["rows"].as_array_mut().unwrap().push(
                        json!({"place":copy.place.seq,"id":copy.env.id,"kind":copy.env.kind}),
                    );
                })
                .await;
                caught_up(&p, 30).await;
                let restarted = service();
                hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
                for m in wakes(&p) {
                    assert_eq!(restarted.handle(&ctx, &m).await, Handled::Done, "{name}");
                }
                assert_eq!(wakes(&p).len(), 1, "{name}");
                let choice = one(&ctx).await.choice;
                assert_eq!(choice.is_ok(), valid, "{name}: {choice:?}");
                // A saved Ready keeps what slice 2 already sent.
                let sent = if saved { before } else { usize::from(valid) };
                assert_eq!(asks(&p).len(), sent, "{name}");
                assert!(answering.findings().is_empty());
            }
        }
    }
}

#[tokio::test]
async fn the_watcher_wakes_a_parked_row_once_its_timeline_catches_up() {
    let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
    let answering = p.answer_requests(&unit).await;
    let mut turns = replayed_writer("done-exact");
    for m in &mut turns {
        inject(&p, m);
    }
    for m in &turns[..turns.len() - 1] {
        play(&ctx, m).await;
    }
    slice_two(&p, &ctx, false).await;
    turn_timeline(&p, &turns.iter().collect::<Vec<_>>(), 30).await;
    play(&ctx, &ready(30, HEAD, Some(40))).await;
    assert!(asks(&p).is_empty());
    let waits = p
        .connect("coordinator")
        .doc_get("doc.coordinator.waits")
        .await;
    assert_eq!(waits.unwrap().unwrap().value["waits"][0]["issue"], 12);
    // Started after the wait was saved, as after a restart.
    let watcher = tokio::spawn(hgl_ai_coordinator::watch(
        ctx.hub.clone(),
        Default::default(),
        Default::default(),
    ));
    caught_up(&p, 30).await;
    p.hub
        .until(|hub| {
            hub.stored().iter().any(|s| {
                s.decode()
                    .is_ok_and(|m| m.body["rule"] == "timeline-caught-up")
            })
        })
        .await;
    watcher.abort();
    let woken = wakes(&p);
    assert_eq!(woken.len(), 1);
    play(&ctx, &woken[0]).await;
    assert_eq!(asks(&p).len(), 1);
    // The routed row no longer waits.
    let waits = p
        .connect("coordinator")
        .doc_get("doc.coordinator.waits")
        .await;
    assert_eq!(waits.unwrap().unwrap().value["waits"], json!([]));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn the_watcher_keeps_a_first_wait_written_while_it_starts() {
    let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
    let answering = p.answer_requests(&unit).await;
    let mut turns = replayed_writer("done-exact");
    for m in &mut turns {
        inject(&p, m);
    }
    for m in &turns[..turns.len() - 1] {
        play(&ctx, m).await;
    }
    slice_two(&p, &ctx, false).await;
    turn_timeline(&p, &turns.iter().collect::<Vec<_>>(), 30).await;
    // Ready parks the row and writes the first wait while the watch starts.
    let (parked, waited) = tokio::sync::oneshot::channel();
    let racing = ctx.clone();
    let race = Box::pin(async move {
        play(&racing, &ready(30, HEAD, Some(40))).await;
        parked.send(()).unwrap();
    });
    let late = Altered {
        race: std::sync::Mutex::new(Some(race)),
        ..Altered::new(&ctx)
    };
    let watcher = tokio::spawn(hgl_ai_coordinator::watch(
        Arc::new(late),
        Default::default(),
        Default::default(),
    ));
    waited.await.unwrap();
    assert!(asks(&p).is_empty());
    caught_up(&p, 30).await;
    p.hub
        .until(|hub| {
            hub.stored().iter().any(|s| {
                s.decode()
                    .is_ok_and(|m| m.body["rule"] == "timeline-caught-up")
            })
        })
        .await;
    watcher.abort();
    let woken = wakes(&p);
    assert_eq!(woken.len(), 1);
    play(&ctx, &woken[0]).await;
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_unreadable_writer_row_inside_the_migration_bound_withholds_the_chain() {
    for case in ["start-note", "start-same-body", "expired-after-recovery"] {
        for archive in [false, true] {
            let name = format!("{case} {archive}");
            let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
            let answering = p.answer_requests(&unit).await;
            let mut turns = replayed_writer(if case == "start-note" {
                case
            } else {
                "start-same-body"
            });
            // Slice 2 folded the start and end and acknowledged the copy.
            for m in &turns[..turns.len() - 1] {
                play(&ctx, m).await;
            }
            slice_two(&p, &ctx, archive).await;
            let expired = case != "expired-after-recovery";
            for m in &mut turns[usize::from(expired)..] {
                inject(&p, m);
            }
            let mut rows: Vec<_> = turns
                .iter()
                .map(|m| json!({"place":m.place.seq,"id":m.env.id,"kind":m.env.kind}))
                .collect();
            if expired {
                // EVT no longer holds the start, under either of its IDs.
                assert!(ctx.hub.fetch(&turns[0].env.id).await.unwrap().is_none());
            }
            let doc = json!({"repo":"demo","issue":12,"rows":rows,
                "folded":{"id":"event-30","place":30}});
            p.connect("state")
                .doc_create("doc.state.timeline.demo.12", doc)
                .await
                .unwrap();
            play(&ctx, &ready(30, HEAD, Some(40))).await;
            caught_up(&p, 30).await;
            wake(&p, &ctx).await;
            if !expired {
                // Recovery compared every row while EVT held it. A later
                // expiry of the start leaves that comparison standing.
                assert_eq!(asks(&p).len(), 1, "{name}");
                rows[0]["id"] = json!("expired-start");
                revise(&p, "state", "doc.state.timeline.demo.12", |doc| {
                    doc["rows"] = json!(rows);
                })
                .await;
                play(&ctx, &changed(40)).await;
                assert!(one(&ctx).await.choice.is_ok(), "{name}");
                assert_eq!(asks(&p).len(), 1, "{name}");
            } else {
                let choice = one(&ctx).await.choice;
                assert_eq!(
                    choice,
                    Err("retained writer history unavailable".into()),
                    "{name}"
                );
                assert!(asks(&p).is_empty(), "{name}");
            }
            assert!(answering.findings().is_empty());
        }
    }
}

#[tokio::test]
async fn a_copy_that_state_never_indexed_is_read_from_its_own_place() {
    // Slice 2 kept the first completion and acknowledged a later event
    // under its ID. State has no row for that event.
    for (case, want) in [
        ("exact", Ok(())),
        ("changed", Err("conflicting turn evidence")),
        ("other-task", Err("conflicting turn evidence")),
        ("expired", Err("retained writer history unavailable")),
        ("expired-later", Ok(())),
    ] {
        for archive in [false, true] {
            let name = format!("{case} {archive}");
            let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
            let answering = p.answer_requests(&unit).await;
            let mut turns = replayed_writer("done-exact");
            let mut copy = turns.pop().unwrap();
            match case {
                "changed" | "expired" => copy.body["family"] = json!("claude"),
                "other-task" => {
                    copy.env.about.as_mut().unwrap().issue = Some(13);
                    copy.body["task"]["issue"] = json!(13);
                    copy.body["seat"]["issue"] = json!(13);
                }
                _ => (),
            }
            for m in &mut turns {
                inject(&p, m);
                play(&ctx, m).await;
            }
            inject(&p, &mut copy);
            slice_two(&p, &ctx, archive).await;
            turn_timeline(&p, &turns.iter().collect::<Vec<_>>(), 30).await;
            let lost = expire(&ctx, [copy.place.seq]);
            let first = if case == "expired" { &lost } else { &ctx };
            play(first, &ready(30, HEAD, Some(40))).await;
            caught_up(&p, 30).await;
            wake(&p, first).await;
            if case == "expired-later" {
                // The comparison made while EVT held the copy still stands.
                play(&lost, &changed(40)).await;
            }
            let choice = one(&lost).await.choice.map(|_| ());
            assert_eq!(choice, want.map_err(String::from), "{name}");
            assert_eq!(asks(&p).len(), usize::from(want.is_ok()), "{name}");
            assert!(answering.findings().is_empty());
        }
    }
}

#[tokio::test]
async fn slice_two_rows_judge_early_deliveries_only_with_the_timeline() {
    for (case, valid) in [("start-replay", true), ("done-extra", false)] {
        for archive in [false, true] {
            let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
            let answering = p.answer_requests(&unit).await;
            let mut turns = replayed_writer(if case == "done-extra" {
                case
            } else {
                "done-exact"
            });
            let mut copy = turns.pop().unwrap();
            for m in &mut turns {
                inject(&p, m);
                play(&ctx, m).await;
            }
            slice_two(&p, &ctx, archive).await;
            let mut retained: Vec<_> = turns.iter().collect();
            // The start's event ID differs from its turn ID, so only the
            // task timeline can resolve it.
            assert_ne!(turns[0].env.id, turns[0].body["id"]);
            let early = if case == "start-replay" {
                turns[0].clone()
            } else {
                inject(&p, &mut copy);
                retained.push(&copy);
                copy.clone()
            };
            play(&ctx, &early).await;
            play(&ctx, &ready(30, HEAD, Some(40))).await;
            assert!(asks(&p).is_empty(), "{case} {archive}");
            // Catch-up alone wakes the row, with no unrelated event.
            turn_timeline(&p, &retained, 30).await;
            caught_up(&p, 30).await;
            wake(&p, &ctx).await;
            let choice = one(&ctx).await.choice;
            assert_eq!(choice.is_ok(), valid, "{case} {archive}: {choice:?}");
            assert_eq!(asks(&p).len(), usize::from(valid), "{case} {archive}");
            assert!(answering.findings().is_empty());
        }
    }
}

#[tokio::test]
async fn a_slice_two_end_without_its_start_needs_its_retained_original() {
    for (case, available, want) in [
        ("direct", true, Ok(())),
        ("direct", false, Err("unverified retained writer evidence")),
        ("envelope", true, Err("conflicting turn evidence")),
        (
            "envelope",
            false,
            Err("unverified retained writer evidence"),
        ),
        // Slice 2 refused a later end under the same ID. State has no row
        // for it.
        ("repeated", true, Ok(())),
        ("duration", true, Err("conflicting turn evidence")),
        (
            "duration-expired",
            true,
            Err("retained writer history unavailable"),
        ),
    ] {
        for archive in [false, true] {
            let name = format!("{case} {available} {archive}");
            let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
            let answering = p.answer_requests(&unit).await;
            let mut turns = pin_handoff("direct", false);
            turns.remove(0);
            for m in &turns {
                play(&ctx, m).await;
            }
            slice_two(&p, &ctx, archive).await;
            let mut retained = pin_handoff(if case == "envelope" { case } else { "direct" }, false);
            retained.remove(0);
            for (i, m) in retained.iter_mut().enumerate() {
                if available || i > 0 {
                    inject(&p, m);
                }
            }
            let mut lost = None;
            if case == "repeated" || case.starts_with("duration") {
                let mut copy = retained[0].clone();
                if case != "repeated" {
                    copy.body["duration_ms"] = json!(1234);
                }
                inject(&p, &mut copy);
                lost = (case == "duration-expired").then_some(copy.place.seq);
            }
            let ctx = expire(&ctx, lost);
            let rows: Vec<_> = retained[usize::from(!available)..].iter().collect();
            turn_timeline(&p, &rows, 30).await;
            play(&ctx, &ready(30, HEAD, Some(40))).await;
            assert!(asks(&p).is_empty(), "{name}");
            caught_up(&p, 30).await;
            wake(&p, &ctx).await;
            let choice = one(&ctx).await.choice.map(|_| ());
            assert_eq!(choice, want.map_err(String::from), "{name}");
            assert_eq!(asks(&p).len(), usize::from(want.is_ok()), "{name}");
            assert!(answering.findings().is_empty());
        }
    }
}

#[tokio::test]
async fn a_parked_row_reads_a_signoffs_history_before_it_can_expire() {
    for archive in [false, true] {
        let (p, unit, ctx, m) = setup_route(19, true, true).await;
        let answering = p.answer_requests(&unit).await;
        let mut before = changed(0);
        before.env.id = "before-the-first-turn".into();
        inject(&p, &mut before);
        let mut end = writer(3);
        end.body["family"] = json!("gpt");
        inject(&p, &mut end);
        slice_two(&p, &ctx, archive).await;
        turn_timeline(&p, &[&end], end.place.seq).await;
        let mut signoff = arch(0, HEAD);
        inject(&p, &mut signoff);
        let d = || originals::revoke("bridge.host-a", signoff.place.seq - 1);
        for e in [&m, &signoff] {
            assert_eq!(d().handle(&ctx, e).await, Handled::Done);
        }
        // The row still waits for state, so nothing is asked yet.
        assert!(asks(&p).is_empty(), "{archive}");
        assert!(all(&p, "note.signoff").is_empty(), "{archive}");
        let ctx = expire(&ctx, [before.place.seq]);
        caught_up(&p, 0).await;
        hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
        assert_eq!(wakes(&p).len(), 1);
        assert_eq!(d().handle(&ctx, &wakes(&p)[0]).await, Handled::Done);
        assert_eq!(asks(&p).len(), 1, "{archive}");
        assert!(all(&p, "note.signoff").is_empty(), "{archive}");
        assert!(originals::unproved(&p).is_empty(), "{archive}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn an_indexed_reading_turn_cannot_become_a_writer_under_its_id() {
    for (case, valid) in [("writer", false), ("exact", true)] {
        let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
        let answering = p.answer_requests(&unit).await;
        let mut turns = replayed_writer("end-exact");
        turns.pop();
        for m in &turns {
            play(&ctx, m).await;
        }
        let mut reader = writer(20);
        reader.env.id = "reader-end".into();
        reader.body["id"] = json!("20261219T090000Z-reader");
        reader.body["can_write"] = json!(false);
        inject(&p, &mut reader);
        let mut copy = reader.clone();
        copy.place.seq = 21;
        if case == "writer" {
            copy.body["can_write"] = json!(true);
        }
        // Deliver the copy before the retained original.
        play(&ctx, &copy).await;
        play(&ctx, &reader).await;
        play(&ctx, &ready(30, HEAD, Some(40))).await;
        let choice = one(&ctx).await.choice;
        assert_eq!(choice.is_ok(), valid, "{case}: {choice:?}");
        assert_eq!(asks(&p).len(), usize::from(valid), "{case}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_reused_reading_turn_id_marks_the_task_its_writer_copy_names() {
    for (case, valid) in [("other-task", false), ("own-end", true)] {
        let (p, unit, ctx, _) = setup_candidate(14, false, false, Some(MAIN), None).await;
        let answering = p.answer_requests(&unit).await;
        let mut turns = replayed_writer("end-exact");
        turns.pop();
        for m in &turns {
            play(&ctx, m).await;
        }
        // A reading turn on task 13 is the retained event for this ID.
        let mut reader = writer(20);
        reader.env.id = "reader-end".into();
        reader.body["id"] = json!("20261219T090000Z-reader");
        reader.body["can_write"] = json!(false);
        reader.body["task"]["issue"] = json!(13);
        reader.body["seat"]["issue"] = json!(13);
        reader.env.about.as_mut().unwrap().issue = Some(13);
        inject(&p, &mut reader);
        if case == "other-task" {
            // Under that ID, a write-capable copy of task 12's own end.
            let mut copy = turns[1].clone();
            copy.env.id = reader.env.id.clone();
            copy.place.seq = 21;
            play(&ctx, &copy).await;
        }
        play(&ctx, &reader).await;
        play(&ctx, &ready(30, HEAD, Some(40))).await;
        let choice = one(&ctx).await.choice;
        assert_eq!(choice.is_ok(), valid, "{case}: {choice:?}");
        assert_eq!(asks(&p).len(), usize::from(valid), "{case}");
        assert!(answering.findings().is_empty());
    }
}

fn second_task(m: &mut Message) {
    let a = m.env.about.as_mut().unwrap();
    a.issue = Some(13);
    if a.pr.is_some() {
        a.pr = Some(41);
    }
    for field in ["task", "seat"] {
        if m.body[field].is_object() {
            m.body[field]["issue"] = json!(13);
        }
    }
    if m.body["ready_authors"].is_object() {
        m.body["ready_authors"]["task"]["issue"] = json!(13);
    }
}

#[tokio::test]
async fn a_writer_conflict_naming_two_tasks_keeps_one_decision_per_task() {
    let (p, unit, ctx, m) = setup_route(14, false, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    assert_eq!(asks(&p).len(), 1);
    // An eligible second task, demo#13 on PR 41.
    labels(&p, &ctx, 8, "demo", 13, "sensitive").await;
    let mut writer13 = writer(10);
    writer13.body["family"] = json!("gpt");
    writer13.body["id"] = json!("20261219T090000Z-thirteen");
    let mut events = vec![
        pr(9, "unlabelled", HEAD, None),
        writer13,
        pr(11, "opened-with-files", HEAD, Some(13)),
        pr(12, "read", HEAD, Some(13)),
        ready(13, HEAD, Some(41)),
    ];
    for e in &mut events {
        second_task(e);
        play(&ctx, e).await;
    }
    assert_eq!(asks(&p).len(), 2);
    // One authenticated EVT ID: a writer end for each task.
    let mut first = writer(20);
    first.env.id = "shared-end".into();
    first.body["family"] = json!("gpt");
    first.body["id"] = json!("20261219T091000Z-shared");
    inject(&p, &mut first);
    let mut copy = first.clone();
    copy.place.seq = 30;
    second_task(&mut copy);
    // Replay the shared trigger, then deliver the original.
    play(&ctx, &copy).await;
    play(&ctx, &copy).await;
    play(&ctx, &first).await;
    let shared: Vec<_> = all(&p, "evt.coordinator.decision")
        .into_iter()
        .filter(|d| d.env.id.starts_with("inputs-30"))
        .collect();
    let mut issues: Vec<_> = shared
        .iter()
        .map(|d| d.env.about.as_ref().unwrap().issue.unwrap())
        .collect();
    issues.sort_unstable();
    assert_eq!(issues, [12, 13], "{shared:?}");
    assert_ne!(shared[0].env.id, shared[1].env.id);
    let rows = inputs(&ctx).await;
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert!(
            row.choice.unwrap_err().contains("conflict"),
            "{:?}",
            row.task
        );
    }
    assert_eq!(asks(&p).len(), 2);
    assert!(answering.findings().is_empty());
}
