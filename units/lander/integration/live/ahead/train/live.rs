//! Select trains through the normal service loop and live host settings.
use super::super::super::queue_renew::{held_at, owed::tail_barrier};
use super::*;
use std::pin::pin;

pub(super) const ROSTER: &str = "doc.lander.trains";

pub(super) fn enable(run: &Run, batch: u32, trains: u32) -> Result<()> {
    let file = run.fleet.dir.path().join("host.toml");
    let text = std::fs::read_to_string(&file)?;
    let text = text.split("[lander.figures]").next().unwrap();
    let text = text.split("train_repositories").next().unwrap();
    std::fs::write(file, format!("{text}train_repositories=['demo']\n"))?;
    run.fleet.figures(&format!(
        "batch={batch}\ntrains={trains}\nretry_seconds={RETRY}\nlease_seconds={}",
        3 * RETRY
    ))
}

#[tokio::test]
async fn the_next_gate_keeps_both_previous_members_as_they_settle() -> Result<()> {
    recheck_after_landing(false).await
}

#[tokio::test]
async fn the_next_gate_leaves_an_unsettled_member_at_the_deadline() -> Result<()> {
    recheck_after_landing(true).await
}

async fn recheck_after_landing(expires: bool) -> Result<()> {
    let (run, later) = repository(&["src/a", "src/b", "src/c", "src/d", "src/d"], 4).await?;
    enable(&run, 2, 4)?;
    if expires {
        run.fleet.figures(&format!(
            "batch=2\ntrains=4\nretry_seconds={RETRY}\nlease_seconds={}\ntrain_recheck_seconds=41",
            3 * RETRY
        ))?;
    }
    idle(&run).await;
    let tip = saved_tip(&run).await?;
    assert_eq!(tip.pr, 35);
    let public = run
        .fleet
        .hub("lander")
        .doc_get("doc.lander.queue.demo")
        .await?
        .unwrap();
    let asks = hgl_ai_lander::queue::read_document("demo", &public.value)?;
    let active: Vec<_> = asks.iter().filter(|a| a.under_way).map(|a| a.pr).collect();
    assert_eq!(active, [34, 35]);
    assert!(asks.iter().filter(|a| a.under_way).all(|a| a.revision > 1));

    let ws = &run.fleet.rig.primary;
    let first = "refs/pull/36/head";
    let second = "refs/pull/37/head";
    let first_head = run.fleet.on(first).await?;
    let second_head = run.fleet.on(second).await?;
    for name in [first, second] {
        ws.run_checked(&["update-ref", "-d", name], None, None)
            .await?;
    }
    pass_tip(&run, &tip).await?;
    tokio::select! {
        () = run.hub.until(|hub| {
            told(hub, 37)
                .last()
                .is_some_and(|m| row(m, 1).1 == "missing pull request head ref")
        }) => {}
        ended = run.lander.work() => panic!("{ended:?}"),
    }
    assert_eq!(landings(&run.hub), [34, 35]);
    assert!(saved_gate(&run).await?.is_null());
    let hub = run.fleet.hub("lander");
    let after = hub.doc_get(KEY).await?.unwrap().value;
    assert_eq!(
        after["train_wait"]["requests"],
        json!(["land-36", "land-37"])
    );

    ws.run_checked(&["update-ref", first, &first_head], None, None)
        .await?;
    if !expires {
        // A newer ask conflicts with #37. It can stage now, while #37 cannot,
        // but must not gain priority over #37 on the next look.
        let [joining]: [Draft; 1] = later.try_into().expect("one later ask");
        assert_eq!(
            run.fleet.ask("coordinator", joining).await?.state,
            Said::Accepted
        );
        caught_up(&run).await?;
    }
    run.fleet.clock.advance(seconds(40));
    let finish = async {
        run.hub
            .until(|hub| {
                told(hub, 36)
                    .last()
                    .is_some_and(|m| row(m, 5).1.contains("waiting for the previous train"))
            })
            .await;
        assert!(saved_gate(&run).await?.is_null());
        if expires {
            // Let the deadline wake the lane without another event or a retry interval.
            run.fleet.clock.advance(seconds(1));
        } else {
            ws.run_checked(&["update-ref", second, &second_head], None, None)
                .await?;
            run.fleet.clock.advance(seconds(40));
        }
        run.hub.until(|hub| gates(hub).len() == 4).await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        done = finish => done?,
        ended = run.lander.work() => panic!("{ended:?}"),
    }
    let doc = hub.doc_get(KEY).await?.unwrap().value;
    let prs: Vec<_> = doc["train_gate"]["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|member| member["staged"]["pr"].as_u64().unwrap())
        .collect();
    assert_eq!(prs, if expires { vec![36] } else { vec![36, 37] });
    assert!(doc["train_wait"].is_null());
    assert_eq!(doc["train_gate"]["members"][0]["staged"]["main"], tip.merge);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_passed_flow_gate_defers_an_unqueued_visit_that_would_fail() -> Result<()> {
    let (run, _) = repository(&["src/a", "src/b"], 1).await?;
    enable(&run, 16, 4)?;
    flow::flow_needs(&run, &["tested"]).await?;
    observe_pull(&run, 35).await?;
    assert!(!run.lander.exercise_train("demo").await?);
    let tip = saved_tip(&run).await?;
    pass_tip(&run, &tip).await?;
    let moves = run.fleet.rig.primary.path().join("hooks/moves-35");
    std::fs::write(&moves, "")?;
    base_edit(&run, 35).await?;
    assert!(run.lander.exercise_train("demo").await?);
    assert_eq!(landings(&run.hub), [34]);
    assert!(moves.exists());
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn an_ask_appended_during_judgement_does_not_delay_a_passed_train() -> Result<()> {
    let (run, later) = repository(&["src/a", "src/b", "src/c"], 1).await?;
    assert!(!run.lander.exercise_train("demo").await?);
    let tip = saved_tip(&run).await?;
    let [waiting, joining]: [Draft; 2] = later.try_into().expect("two more asks");
    assert_eq!(
        run.fleet.ask("coordinator", waiting).await?.state,
        Said::Accepted
    );
    caught_up(&run).await?;
    assert!(!run.lander.exercise_train("demo").await?);
    let status = told(&run.hub, 35).pop().unwrap();
    assert!(row(&status, 9).1.starts_with("next train member"));

    pass_tip(&run, &tip).await?;
    let hub = run.fleet.hub("lander");
    let mut visits = hub.doc_get(VISITS).await?.unwrap();
    visits.value["seen"].as_object_mut().unwrap().remove("35");
    hub.doc_update(VISITS, visits.value, visits.revision)
        .await?;
    let hooks = run.fleet.rig.primary.path().join("hooks");
    std::fs::write(hooks.join("moves-35"), "")?;
    base_edit(&run, 35).await?;
    let questions = run.fleet.rig.primary.path().join("hooks/questions");
    let before = std::fs::read_to_string(&questions)?.len();
    let mut round = pin!(run.lander.exercise_train("demo"));
    let judging = held_at(&run.hub, round.as_mut(), "get:doc.rules.rules", |_| {
        let asked = std::fs::read_to_string(&questions).unwrap();
        asked[before..].lines().any(|pr| pr == "34")
    })
    .await;
    let reply = run.fleet.ask("coordinator", joining).await;
    judging.open();
    assert_eq!(reply?.state, Said::Accepted);
    assert!(round.await?);
    assert_eq!(landings(&run.hub), [34]);
    assert_eq!(run.fleet.on(MAIN).await?, tip.merge);
    let queued = run.fleet.asks().await?;
    let prs: Vec<_> = queued
        .as_array()
        .unwrap()
        .iter()
        .map(|ask| &ask["pr"])
        .collect();
    assert_eq!(prs, [&json!(35), &json!(36)]);
    let asked = std::fs::read_to_string(questions)?;
    assert!(asked[before..].lines().all(|pr| pr == "34"), "{asked}");
    assert!(hooks.join("moves-35").exists());
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_verdict_during_later_judgement_lands_in_the_next_round() -> Result<()> {
    let (run, later) = repository(&["src/a", "src/b"], 1).await?;
    assert!(!run.lander.exercise_train("demo").await?);
    let tip = saved_tip(&run).await?;
    for ask in later {
        let reply = run.fleet.ask("coordinator", ask).await?;
        assert_eq!(reply.state, Said::Accepted);
    }
    caught_up(&run).await?;

    let questions = run.fleet.rig.primary.path().join("hooks/questions");
    let before = std::fs::read_to_string(&questions)?.len();
    let mut round = pin!(run.lander.exercise_train("demo"));
    let judging = held_at(&run.hub, round.as_mut(), "get:doc.rules.rules", |_| {
        let asked = std::fs::read_to_string(&questions).unwrap();
        asked[before..].lines().any(|pr| pr == "35")
    })
    .await;
    let passed = pass_tip(&run, &tip).await;
    judging.open();
    passed?;
    assert!(!round.await?);
    assert!(landings(&run.hub).is_empty());
    let status = told(&run.hub, 35).pop().unwrap();
    assert!(row(&status, 9).1.starts_with("next train member"));

    assert!(run.lander.exercise_train("demo").await?);
    assert_eq!(landings(&run.hub), [34]);
    run.running.stop().await?;
    Ok(())
}

async fn batch_rules(run: &Run, rows: Value) -> Result<()> {
    let rules = run.fleet.hub("rules");
    let key = "doc.rules.rules";
    let mut doc = rules.doc_get(key).await?.unwrap();
    doc.value["lander"] = json!({"batch": rows});
    rules.doc_update(key, doc.value, doc.revision).await?;
    Ok(())
}

#[tokio::test]
async fn a_withdrawal_reforms_an_oversized_train_under_the_new_limit() -> Result<()> {
    let (run, _) = repository(&["src/a", "src/b", "src/c"], 3).await?;
    enable(&run, 0, 4)?;
    batch_rules(&run, json!({"demo":3})).await?;
    idle(&run).await;
    let tip = saved_tip(&run).await?;
    assert_eq!(tip.pr, 36);
    assert_eq!(gates(&run.hub).len(), 2);

    batch_rules(&run, json!({"demo":1})).await?;
    stack::leaves(&run, 36).await?;
    pass_tip(&run, &tip).await?;
    idle(&run).await;
    assert_eq!(saved_tip(&run).await?.pr, 34);
    assert_eq!(gates(&run.hub).len(), 4);
    assert!(landings(&run.hub).is_empty());
    assert!(run.hub.writes().iter().filter(|w| w.name == KEY).all(|w| {
        w.value["train_gate"]["members"]
            .as_array()
            .is_none_or(|m| m.len() != 2)
    }));
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_withdrawal_during_a_pause_drains_the_gate_without_replacing_it() -> Result<()> {
    let (run, _) = repository(&["src/a", "src/b"], 2).await?;
    enable(&run, 2, 1)?;
    idle(&run).await;
    let jobs = stated(&run.hub, GATE);
    assert_eq!(jobs.len(), 2);
    batch_rules(&run, json!({"demo":0})).await?;
    stack::leaves(&run, 35).await?;
    idle(&run).await;
    let lander = run.fleet.hub("lander");
    for job in &jobs {
        let id = job.body["id"].as_str().unwrap();
        assert!(
            lander
                .doc_get(&format!("doc.lander.cancel.{id}"))
                .await?
                .is_some()
        );
        ends(&run, job).await?;
    }
    idle(&run).await;
    assert!(saved_gate(&run).await?.is_null());
    assert_eq!(lander.doc_get(ROSTER).await?.unwrap().value, json!([]));
    assert_eq!(gates(&run.hub).len(), 2);
    assert_eq!(run.fleet.asks().await?[0]["pr"], 34);
    assert!(landings(&run.hub).is_empty());

    batch_rules(&run, json!({"demo":1})).await?;
    idle(&run).await;
    assert_eq!(saved_tip(&run).await?.pr, 34);
    assert_eq!(gates(&run.hub).len(), 4);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_pause_during_isolation_holds_a_restart_with_stale_evidence() -> Result<()> {
    pause_during_isolation(true).await
}

#[tokio::test]
async fn a_pause_during_isolation_holds_a_new_probe() -> Result<()> {
    pause_during_isolation(false).await
}

async fn pause_during_isolation(stale: bool) -> Result<()> {
    let (mut run, _) = repository(&["src/a", "src/b"], 2).await?;
    let arm = tail_barrier(&mut run.fleet);
    let run = run.restarted().await?;
    enable(&run, 2, 1)?;
    idle(&run).await;
    let original = saved_gate(&run).await?;
    let tip = saved_tip(&run).await?;
    let jobs = answer_tip(&run, &tip, Work::BuildFails).await?;
    {
        let mut round = pin!(idle(&run));
        let drain = held_at(
            &run.hub,
            round.as_mut(),
            "newest:doc.builder.build.",
            |_| true,
        )
        .await;
        if stale {
            let builder = run.fleet.hub("builder");
            for job in &jobs {
                let key = build_of(job);
                let doc = builder.doc_get(&key).await?.unwrap();
                builder.doc_update(&key, doc.value, doc.revision).await?;
            }
            batch_rules(&run, json!({"demo":0})).await?;
            drain.open();
        } else {
            let reading = arm();
            drain.open();
            let resume = tokio::select! {
                () = round.as_mut() => panic!("isolation ended before reading the event tail"),
                resume = reading => resume?,
            };
            batch_rules(&run, json!({"demo":0})).await?;
            resume.notify_one();
        }
        round.await;
    }
    assert_eq!(saved_gate(&run).await?, original);
    assert_eq!(gates(&run.hub).len(), 2);
    assert!(stated(&run.hub, REFUSED).is_empty());
    assert!(
        row(&told(&run.hub, 34).pop().unwrap(), 5)
            .1
            .contains("lander.batch is 0")
    );
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_pause_preserves_the_gate_when_its_platforms_change() -> Result<()> {
    let (run, _) = repository(&["src/a"], 1).await?;
    enable(&run, 2, 1)?;
    idle_with(&run, |h| gates(h).len() == 2).await;
    let original = saved_gate(&run).await?;
    let jobs = stated(&run.hub, GATE);
    assert_eq!(jobs.len(), 2);
    batch_rules(&run, json!({"demo":0})).await?;
    let rows = "tiers.2.review_receipt=false\n[github.gate.demo.units.repository]\nverdicts=['linux-x86_64']\n";
    Fleet::rows(run.fleet.dir.path(), rows)?;
    for job in &jobs {
        ends(&run, job).await?;
    }
    let paused = |h: &MemoryHub| {
        let last = told(h, 34).pop();
        last.is_some_and(|m| row(&m, 5).1.contains("lander.batch is 0"))
    };
    idle_with(&run, paused).await;
    assert_eq!(saved_gate(&run).await?, original);
    assert_eq!(gates(&run.hub).len(), 2);

    batch_rules(&run, json!({"demo":1})).await?;
    idle_with(&run, |h| gates(h).len() == 3).await;
    assert_eq!(
        saved_gate(&run).await?["platforms"],
        json!(["linux-x86_64"])
    );
    assert_eq!(gates(&run.hub).len(), 3);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn unreadable_rules_after_reservation_free_the_place_before_retry() -> Result<()> {
    let (run, _) = repository(&["src/a"], 1).await?;
    enable(&run, 2, 1)?;
    let lander = run.fleet.hub("lander");
    lander.doc_create(ROSTER, json!([])).await?;
    {
        let mut round = pin!(idle(&run));
        let reserved = held_at(&run.hub, round.as_mut(), &format!("wrote:{ROSTER}"), |_| {
            true
        })
        .await;
        assert_eq!(
            lander.doc_get(ROSTER).await?.unwrap().value,
            json!(["demo"])
        );
        batch_rules(&run, json!({"demo":65})).await?;
        reserved.open();
        round.await;
    }
    assert_eq!(lander.doc_get(ROSTER).await?.unwrap().value, json!([]));
    assert!(saved_gate(&run).await?.is_null());
    assert!(gates(&run.hub).is_empty());

    idle(&run).await;
    assert_eq!(lander.doc_get(ROSTER).await?.unwrap().value, json!([]));
    assert!(gates(&run.hub).is_empty());
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn unreadable_rules_preserve_the_saved_gate_until_the_next_look() -> Result<()> {
    let (run, _) = repository(&["src/a", "src/b"], 2).await?;
    enable(&run, 2, 4)?;
    idle(&run).await;
    let gate = saved_gate(&run).await?;
    let tip = saved_tip(&run).await?;
    batch_rules(&run, json!({"demo":65})).await?;
    pass_tip(&run, &tip).await?;
    idle(&run).await;
    assert_eq!(saved_gate(&run).await?, gate);
    let lander = run.fleet.hub("lander");
    assert_eq!(
        lander.doc_get(ROSTER).await?.unwrap().value,
        json!(["demo"])
    );
    assert!(landings(&run.hub).is_empty());
    assert!(
        told(&run.hub, 34).last().unwrap().body["summary"]
            .as_str()
            .unwrap()
            .contains("lander.batch unavailable")
    );

    batch_rules(&run, json!({"demo":0})).await?;
    idle(&run).await;
    assert_eq!(landings(&run.hub), [34, 35]);
    assert_eq!(gates(&run.hub).len(), 2);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn normal_loop_limits_the_batch_and_waits_for_a_place() -> Result<()> {
    let work = Work::Planned(TESTS, &[("unit", false)]);
    let (run, _) = repository_play(TESTS, &["src/a", "src/b", "src/c"], 3, work).await?;
    batch_rules(&run, json!({"other": 1})).await?;
    enable(&run, 0, 4)?;
    idle_with(&run, |h| says(h, 34, "figures.batch 0 (host)")).await;
    assert!(gates(&run.hub).is_empty());

    enable(&run, 2, 0)?;
    run.until(|h| {
        told(h, 36)
            .last()
            .is_some_and(|m| row(m, 5).1.contains("figures.trains"))
    })
    .await?;
    assert!(gates(&run.hub).is_empty());
    enable(&run, 2, 4)?;
    run.until(|h| {
        landed(h)
            && h.writes()
                .iter()
                .any(|w| w.name == ROSTER && w.value == json!([]))
    })
    .await?;
    assert_eq!(landings(&run.hub), [34, 35, 36]);
    let sent = attempts(&run.fleet.rig.primary);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["land"]["members"].as_array().unwrap().len(), 2);
    assert_eq!(sent[1]["land"]["pr"], 36);
    let jobs = stated(&run.hub, GATE);
    assert_eq!(jobs.len(), 4);
    for job in &jobs[2..] {
        assert_eq!(job.body["base"], sent[0]["land"]["tip"]);
    }
    run.running.stop().await?;
    Ok(())
}

async fn missing_fork(run: &Run) -> Result<()> {
    let hooks = run.fleet.rig.primary.path().join("hooks");
    std::fs::write(hooks.join("missing-fork-36"), "")?;
    let opened = Draft::new("evt.forge.pr", json!({"kind":"pull-request-opened"}));
    let about = About {
        repo: Some("demo".into()),
        pr: Some(36),
        ..Default::default()
    };
    run.fleet.hub("forge").publish(opened.about(about)).await?;
    caught_up(run).await
}

#[tokio::test]
async fn a_missing_fork_allows_an_unrelated_train_only_with_a_known_base() -> Result<()> {
    let (run, _) = repository_play(TESTS, &["src/a"], 1, PASS).await?;
    enable(&run, 16, 4)?;
    let hooks = run.fleet.rig.primary.path().join("hooks");
    std::fs::write(hooks.join("missing-base"), "")?;
    missing_fork(&run).await?;
    idle(&run).await;
    let hub = run.fleet.hub("lander");
    let seen = hub.doc_get(VISITS).await?.unwrap();
    assert!(seen.value["refused"]["36"].is_null());
    assert!(gates(&run.hub).is_empty());
    assert!(landings(&run.hub).is_empty());

    // The identity probe works in both cases. Only the question about
    // queued PR 34 now proves the base exists. PR 36 remains unqueued.
    std::fs::remove_file(hooks.join("missing-base"))?;
    run.until(landed).await?;
    assert_eq!(landings(&run.hub), [34]);
    let seen = hub.doc_get(VISITS).await?.unwrap();
    assert!(seen.value["refused"]["36"].is_null());
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_missing_fork_keeps_its_lost_visit_cutoff_after_restart() -> Result<()> {
    use hgl_ai_lander::visits::Visits;

    // PR 35 is either unqueued or asked twice while its fork is missing.
    for queued in [1, 2] {
        let (run, _) = repository(&["src/a", "src/b"], queued).await?;
        enable(&run, 16, 1)?;
        let hub = run.fleet.hub("lander");
        let mut doc = hub.doc_get(VISITS).await?.unwrap();
        doc.value["seen"]["35"] = json!("damaged");
        hub.doc_update(VISITS, doc.value, doc.revision).await?;
        let hooks = run.fleet.rig.primary.path().join("hooks");
        let missing = hooks.join("missing-fork-35");
        std::fs::write(&missing, "")?;
        idle(&run).await;
        assert_eq!(saved_tip(&run).await?.pr, 34);
        let saved = hub.doc_get(VISITS).await?.unwrap().value;
        assert!(saved["unsure"].is_null());
        let row = &saved["refused"]["35"];
        assert_eq!(row["local"], json!(false));
        assert_eq!(row["unsure"], json!(true));

        // The same head becomes visible without another Forge event.
        let run = run.restarted().await?;
        std::fs::remove_file(missing)?;
        let before = hub.events_tail().await?.seq;
        idle(&run).await;
        let visits = Visits::load(hub, "demo").await?;
        let after = visits.after(35, visits.evt().await?.created).unwrap();
        assert!(after >= before);
        assert_eq!(visits.began(35), Some(after + 1));
        run.running.stop().await?;
    }
    Ok(())
}

async fn observe_pull(run: &Run, pr: u64) -> Result<()> {
    // The fixture normally puts told at u64::MAX. Let the initial
    // Forge read and any later base edits advance it normally.
    let hub = run.fleet.hub("lander");
    let mut seen = hub.doc_get(VISITS).await?.unwrap();
    seen.value["seen"][pr.to_string()]["told"] = json!(0);
    hub.doc_update(VISITS, seen.value, seen.revision).await?;
    Ok(())
}

async fn base_edit(run: &Run, pr: u64) -> Result<()> {
    let edit = Draft::new(
        "evt.forge.pr",
        json!({"kind":"pull-request-edited","base_changed":true}),
    )
    .about(About {
        repo: Some("demo".into()),
        pr: Some(pr),
        ..Default::default()
    });
    run.fleet.hub("forge").publish(edit).await?;
    caught_up(run).await
}

#[tokio::test]
async fn the_base_recovers_between_the_first_question_and_confirmation() -> Result<()> {
    let (run, _) = repository(&["src/a", "src/b"], 2).await?;
    observe_pull(&run, 34).await?;
    enable(&run, 16, 1)?;
    let hooks = run.fleet.rig.primary.path().join("hooks");
    let once = hooks.join("missing-base-once-34");
    std::fs::write(&once, "")?;
    idle(&run).await;
    assert!(!once.exists());
    let questions = std::fs::read_to_string(hooks.join("questions"))?;
    assert!(questions.contains("34\n35\n34\n"), "{questions}");
    let hub = run.fleet.hub("lander");
    let seen = hub.doc_get(VISITS).await?.unwrap();
    assert!(seen.value["refused"]["34"].is_null());
    let doc = hub.doc_get(KEY).await?.unwrap();
    let members = doc.value["train_gate"]["members"].as_array().unwrap();
    assert_eq!(members.len(), 2);
    let tip = saved_tip(&run).await?;
    let run = run.restarted().await?;
    pass_tip(&run, &tip).await?;
    run.until(landed).await?;
    assert_eq!(landings(&run.hub), [34, 35]);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn retargeting_one_member_drains_the_gate_and_leaves_the_other_free() -> Result<()> {
    let (run, _) = repository(&["src/a", "src/b"], 2).await?;
    observe_pull(&run, 34).await?;
    enable(&run, 16, 4)?;
    idle(&run).await;
    let old = saved_tip(&run).await?;
    let hooks = run.fleet.rig.primary.path().join("hooks");
    std::fs::write(hooks.join("retargeted-34"), "")?;
    base_edit(&run, 34).await?;
    idle(&run).await;
    assert_eq!(gates(&run.hub).len(), 2);
    let status = told(&run.hub, 34);
    let reason = row(status.last().unwrap(), 5).1;
    assert!(reason.contains("receiver refused"), "{reason}");
    let run = run.restarted().await?;
    pass_tip(&run, &old).await?;
    idle(&run).await;
    assert_eq!(gates(&run.hub).len(), 4);
    let next = saved_tip(&run).await?;
    assert_eq!(next.pr, 35);
    assert_eq!(next.main, run.fleet.rig.staged.main);
    assert_ne!(next.merge, old.merge);
    pass_tip(&run, &next).await?;
    idle(&run).await;
    assert_eq!(landings(&run.hub), [35]);
    assert_eq!(run.fleet.asks().await?[0]["pr"], 34);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn pause_after_restart_drains_before_releasing_the_repository() -> Result<()> {
    let (run, _) = repository(&["src/a", "src/b"], 2).await?;
    enable(&run, 16, 4)?;
    run.until(|h| !told(h, 35).is_empty()).await?;
    let hub = run.fleet.hub("lander");
    let tip = saved_tip(&run).await?;
    assert_eq!(hub.doc_get(ROSTER).await?.unwrap().value, json!(["demo"]));
    enable(&run, 0, 4)?;
    let run = run.restarted().await?;
    idle(&run).await;
    assert_eq!(hub.doc_get(ROSTER).await?.unwrap().value, json!(["demo"]));
    assert!(hub.doc_get(KEY).await?.unwrap().value["train_gate"].is_object());
    pass_tip(&run, &tip).await?;
    run.until(|h| {
        h.writes()
            .iter()
            .any(|w| w.name == ROSTER && w.value == json!([]))
    })
    .await?;
    assert!(hub.doc_get(KEY).await?.unwrap().value["train_gate"].is_null());
    assert_eq!(run.fleet.asks().await?.as_array().unwrap().len(), 2);
    assert_eq!(gates(&run.hub).len(), 2);
    assert!(attempts(&run.fleet.rig.primary).is_empty());
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_replacement_pass_does_not_free_a_running_release_test() -> Result<()> {
    let (run, _) = repository(&["src/a", "src/b"], 2).await?;
    let (members, _) = run.lander.preview_train_gate("demo").await?;
    let tip = &members[1];
    pass_tip(&run, tip).await?;
    let builder = run.fleet.hub("builder");
    let tester = run.fleet.hub("tester");
    let first = &stated(&run.hub, GATE)[0];
    let id = first.body["id"].as_str().unwrap();
    let key = format!("doc.builder.build.{id}");
    let mut build = builder.doc_get(&key).await?.unwrap();
    let verdict = stated(&run.hub, "evt.tester.verdict")
        .into_iter()
        .find(|m| m.body["build"] == id)
        .unwrap();
    let run_key = format!("doc.tester.run.{}", verdict.body["id"].as_str().unwrap());
    let mut old = tester.doc_get(&run_key).await?.unwrap();
    old.value["status"] = json!("running");
    let revision = tester
        .doc_update(&run_key, old.value.clone(), old.revision)
        .await?;
    build.value["replaced"] = json!("20261218-010000-000004");
    builder
        .doc_update(&key, build.value, build.revision)
        .await?;
    assert!(!run.lander.exercise_train("demo").await?);
    let jobs = stated(&run.hub, GATE);
    assert_eq!(jobs.len(), 3);
    let replacement = &jobs[2];
    assert_eq!(replacement.body["platform"], first.body["platform"]);
    answer_gate(
        builder.as_ref(),
        tester.as_ref(),
        Work::Planned(TESTS, &[("unit", false)]),
        replacement,
        replacement.body["id"].as_str().unwrap(),
        &tip.tree,
    )
    .await?;
    caught_up(&run).await?;
    assert!(!run.lander.exercise_train("demo").await?);
    assert_eq!(stated(&run.hub, GATE).len(), 3);
    assert!(
        row(told(&run.hub, 34).last().unwrap(), 5)
            .1
            .contains("earlier gate")
    );
    assert!(attempts(&run.fleet.rig.primary).is_empty());
    old.value["status"] = json!("stopped");
    tester.doc_update(&run_key, old.value, revision).await?;
    assert!(run.lander.exercise_train("demo").await?);
    assert_eq!(landings(&run.hub), [34, 35]);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_negative_reply_cannot_hide_an_owned_build_on_a_main_move() -> Result<()> {
    let (run, _) = repository(&["src/a"], 1).await?;
    let (members, _) = run.lander.preview_train_gate("demo").await?;
    let jobs = stated(&run.hub, GATE);
    let linux = jobs.iter().find(|m| m.body["platform"] == "linux").unwrap();
    let mac = jobs.iter().find(|m| m.body["platform"] == "macos").unwrap();
    super::super::super::queue_renew::edit(&run.fleet, |raw| {
        raw["train_answers"][&linux.env.id][1] = json!({"Late":{"again":run.fleet.clock.now()}});
        raw["train_answers"][&mac.env.id][1] =
            json!({"Refused":{"why":"damaged","again":run.fleet.clock.now()}});
    })
    .await?;
    let run = run.restarted().await?;
    caught_up(&run).await?;
    assert!(!run.lander.exercise_train("demo").await?);
    assert_eq!(stated(&run.hub, GATE).len(), 2);
    answer_gate(
        run.fleet.hub("builder").as_ref(),
        run.fleet.hub("tester").as_ref(),
        Work::BuildFails,
        mac,
        mac.body["id"].as_str().unwrap(),
        &members[0].tree,
    )
    .await?;
    let ws = &run.fleet.rig.primary;
    let main = with_text(ws, &members[0].main, "manual", "moved\n").await?;
    ws.run_checked(&["update-ref", MAIN, &main], None, None)
        .await?;
    caught_up(&run).await?;
    assert!(!run.lander.exercise_train("demo").await?);
    assert_eq!(stated(&run.hub, GATE).len(), 2);
    let builder = run.fleet.hub("builder");
    let key = format!("doc.builder.build.{}", linux.body["id"].as_str().unwrap());
    let mut build = builder.doc_get(&key).await?.unwrap();
    build.value["status"] = json!("stopped");
    builder
        .doc_update(&key, build.value, build.revision)
        .await?;
    assert!(!run.lander.exercise_train("demo").await?);
    assert_eq!(stated(&run.hub, GATE).len(), 4);
    run.running.stop().await?;
    Ok(())
}

/// Two changes, the second with a task that needs tier 3. Its label says 2.
pub(super) async fn second_below_its_tier() -> Result<Run> {
    let (run, _) = repository(&["src/a", "src/b"], 2).await?;
    enable(&run, 2, 1)?;
    run.fleet.adaptor.on_result(|doc| {
        if doc["pr"] == 35 {
            doc["read"]["subjects"][1]["labels"]["names"] = json!(["risk:sensitive"]);
        }
    });
    let head = run.fleet.on("refs/pull/35/head").await?;
    run.fleet.adaptor.refresh(35, &head, None).await?;
    Ok(run)
}

/// Only the second is told a minimum tier, on the published `main`. Gives its line 9.
pub(super) async fn second_told_its_minimum(run: &Run) -> Result<String> {
    let main = run.fleet.on(MAIN).await?;
    let last = told(&run.hub, 35).pop().unwrap();
    assert_eq!(last.body["main"], json!(main));
    assert_eq!(last.body["minimum_tier"], 3, "{}", last.body);
    let first = told(&run.hub, 34).pop().unwrap();
    assert!(first.body.get("minimum_tier").is_none());
    Ok(row(&last, 9).1.to_owned())
}

/// The second change is staged on the first. Its minimum tier is of the published `main`.
#[tokio::test]
async fn a_later_member_below_its_tier_is_told_the_minimum_on_published_main() -> Result<()> {
    let run = second_below_its_tier().await?;
    let both = |hub: &MemoryHub| [34, 35].iter().all(|pr| !told(hub, *pr).is_empty());
    until(&run.lander, &run.hub, both).await;
    let batch = second_told_its_minimum(&run).await?;
    assert!(batch.starts_with("waiting to join the train on "));
    run.running.stop().await?;
    Ok(())
}

/// Let the service reach its first wait without advancing scripted time.
pub(super) async fn idle(run: &Run) {
    tokio::select! {
        () = run.idle.notified() => {}
        ended = run.lander.work() => panic!("{ended:?}"),
    }
}

/// [idle], by when this has to be so.
async fn idle_with(run: &Run, done: impl Fn(&MemoryHub) -> bool) {
    idle(run).await;
    let last = stated(&run.hub, STATUS).pop().map(|m| m.body);
    let gates = gates(&run.hub);
    assert!(done(&run.hub), "at rest with {gates:?}, {last:?}");
}

/// The last status of this pull request says so.
fn says(hub: &MemoryHub, pr: u64, what: &str) -> bool {
    let last = told(hub, pr).pop();
    last.is_some_and(|m| m.body["summary"].as_str().unwrap().contains(what))
}

pub(super) async fn saved_tip(run: &Run) -> Result<Staged> {
    let doc = run.fleet.hub("lander").doc_get(KEY).await?.unwrap();
    let members = doc.value["train_gate"]["members"].as_array().unwrap();
    Ok(serde_json::from_value(
        members.last().unwrap()["staged"].clone(),
    )?)
}

#[tokio::test]
async fn individual_work_drains_but_its_history_and_pass_do_not_control_handoff() -> Result<()> {
    let (run, _) = repository(&["src/a"], 1).await?;
    idle(&run).await;
    let jobs = stated(&run.hub, GATE);
    assert_eq!(jobs.len(), 2);
    let hub = run.fleet.hub("lander");
    assert!(hub.doc_get(KEY).await?.unwrap().value["gates"].is_array());
    enable(&run, 16, 4)?;
    idle(&run).await;
    assert!(
        row(told(&run.hub, 34).last().unwrap(), 5)
            .1
            .contains("individual")
    );
    assert!(hub.doc_get(ROSTER).await?.is_none());
    answer_jobs(&run, &jobs, &run.fleet.rig.staged.tree, PASS).await?;
    let tester = run.fleet.hub("tester");
    let verdict = &stated(&run.hub, "evt.tester.verdict")[0];
    let key = format!("doc.tester.run.{}", verdict.body["id"].as_str().unwrap());
    let mut release = tester.doc_get(&key).await?.unwrap();
    release.value["status"] = json!("running");
    let revision = tester
        .doc_update(&key, release.value.clone(), release.revision)
        .await?;
    idle(&run).await;
    assert_eq!(gates(&run.hub).len(), 2);
    release.value["status"] = json!("pass");
    tester.doc_update(&key, release.value, revision).await?;
    enable(&run, 0, 4)?;
    idle(&run).await;
    assert!(
        row(told(&run.hub, 34).last().unwrap(), 5)
            .1
            .contains("figures.batch")
    );
    assert!(attempts(&run.fleet.rig.primary).is_empty());
    let ws = &run.fleet.rig.primary;
    let main = with_text(ws, &run.fleet.rig.staged.main, "manual", "moved\n").await?;
    super::super::super::follow::moved(&run.fleet, &main).await?;
    enable(&run, 16, 4)?;
    idle(&run).await;
    assert_eq!(saved_tip(&run).await?.main, main);
    assert_eq!(gates(&run.hub).len(), 4);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn damaged_roster_does_not_stop_single_landings() -> Result<()> {
    let work = Work::Planned(TESTS, &[("unit", false)]);
    let (run, _) = repository_play(TESTS, &["src/a"], 1, work).await?;
    let hub = run.fleet.hub("lander");
    let revision = hub.doc_create(ROSTER, json!({"broken":true})).await?;
    run.until(landed).await?;
    assert_eq!(hub.doc_get(ROSTER).await?.unwrap().revision, revision);
    assert_eq!(landings(&run.hub), [34]);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn following_after_restart_releases_only_after_the_gate_finishes() -> Result<()> {
    let losses = [Loss::Mark, Loss::MarkDamaged, Loss::AllButSent];
    for loss in std::iter::once(None).chain(losses.map(Some)) {
        let (run, _) = repository(&["src/a"], 1).await?;
        enable(&run, 16, 4)?;
        idle(&run).await;
        let tip = saved_tip(&run).await?;
        let mut unread = None;
        if let Some(loss) = loss {
            let lose = |raw: &mut Value| lose_place(raw, loss);
            let (_, old) = super::super::super::queue_renew::edit(&run.fleet, lose).await?;
            // Without the mark alone it still reads.
            unread = (loss != Loss::Mark).then_some(old);
        }
        super::super::super::follow::settings(&run.fleet, "followed=true")?;
        let run = run.restarted().await?;
        let hub = run.fleet.hub("lander");
        idle(&run).await;
        assert_eq!(hub.doc_get(ROSTER).await?.unwrap().value, json!(["demo"]));
        assert_eq!(saved_tip(&run).await?, tip);
        if let Some(old) = unread {
            super::super::super::unread::rebuilt(&run.fleet, KEY, &old).await?;
        }
        pass_tip(&run, &tip).await?;
        idle(&run).await;
        let doc = hub.doc_get(KEY).await?.unwrap().value;
        for key in ["train_place", "train_gate", "train_sent"] {
            assert!(doc.get(key).is_none(), "{key}");
        }
        assert_eq!(hub.doc_get(ROSTER).await?.unwrap().value, json!([]));
        assert_eq!(run.fleet.asks().await?.as_array().unwrap().len(), 1);
        assert!(attempts(&run.fleet.rig.primary).is_empty());
        run.running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_renewed_queue_keeps_the_place_of_a_gate_left_in_the_saved_send() -> Result<()> {
    use super::super::super::queue_renew::{done, edit, renewal};
    let (run, _) = repository(&["src/a"], 1).await?;
    enable(&run, 16, 4)?;
    idle(&run).await;
    let tip = saved_tip(&run).await?;
    let (at, _) = edit(&run.fleet, |raw| lose_place(raw, Loss::AllButSent)).await?;
    enable(&run, 0, 4)?;
    let run = run.restarted().await?;
    done(renewal(&run.fleet, at).await?);
    let hub = run.fleet.hub("lander");
    let doc = hub.doc_get(KEY).await?.unwrap().value;
    assert_eq!(doc["train_place"], true);
    idle(&run).await;
    assert_eq!(hub.doc_get(ROSTER).await?.unwrap().value, json!(["demo"]));
    pass_tip(&run, &tip).await?;
    run.until(|h| {
        h.writes()
            .iter()
            .any(|w| w.name == ROSTER && w.value == json!([]))
    })
    .await?;
    assert!(hub.doc_get(KEY).await?.unwrap().value["train_gate"].is_null());
    run.running.stop().await?;
    Ok(())
}

/// What the journal lost of its reservation.
#[derive(Clone, Copy, PartialEq)]
enum Loss {
    Mark,
    MarkDamaged,
    /// All of the train but the saved send.
    AllButSent,
}

fn lose_place(raw: &mut Value, loss: Loss) {
    let raw = raw.as_object_mut().unwrap();
    assert_eq!(raw.remove("train_place"), Some(json!(true)));
    match loss {
        Loss::Mark => {}
        Loss::MarkDamaged => _ = raw.insert("train_place".into(), json!("damaged")),
        Loss::AllButSent => {
            for key in ["train_gate", "train_jobs", "train_answers"] {
                raw.remove(key);
            }
            assert!(raw["train_sent"]["train_gate"].is_object());
        }
    }
}

#[tokio::test]
async fn id_taken_retries_and_lands_without_waiting_for_or_stopping_the_foreign_build() -> Result<()>
{
    let (run, _) = repository(&["src/a"], 1).await?;
    let (members, _) = run.lander.preview_train_gate("demo").await?;
    let first = &stated(&run.hub, GATE)[0];
    let id = first.body["id"].as_str().unwrap();
    let key = format!("doc.builder.build.{id}");
    let builder = run.fleet.hub("builder");
    let mut foreign = builder.doc_get(&key).await?.unwrap();
    foreign.value["asked"]["request"]["env"]["id"] = json!("another-request");
    let revision = builder
        .doc_update(&key, foreign.value, foreign.revision)
        .await?;
    super::super::super::queue_renew::edit(&run.fleet, |raw| {
        raw["train_answers"][&first.env.id][1] = json!({"Refused":{
            "why":"build id is already taken", "again":run.fleet.clock.now()
        }});
    })
    .await?;
    let run = run.restarted().await?;
    caught_up(&run).await?;
    assert!(!run.lander.exercise_train("demo").await?);
    let jobs = stated(&run.hub, GATE);
    assert_eq!(jobs.len(), 3);
    assert_eq!(jobs[2].body["platform"], first.body["platform"]);
    answer_jobs(&run, &jobs[1..], &members[0].tree, PASS).await?;
    assert!(run.lander.exercise_train("demo").await?);
    assert_eq!(builder.doc_get(&key).await?.unwrap().revision, revision);
    assert!(
        builder
            .doc_get(&format!("doc.lander.cancel.{id}"))
            .await?
            .is_none()
    );
    run.running.stop().await?;
    Ok(())
}

/// The next lander on a train whose first request has no saved reply, and still time to
/// come. The other job was stopped.
async fn lost_reply() -> Result<(Run, Message, String)> {
    let (run, _) = repository(&["src/a"], 1).await?;
    enable(&run, 16, 4)?;
    idle(&run).await;
    let mut jobs = stated(&run.hub, GATE);
    assert_eq!(jobs.len(), 2);
    ends(&run, &jobs.pop().unwrap()).await?;
    let first = jobs.pop().unwrap();
    let until = run.fleet.clock.now() + seconds(900);
    super::super::super::queue_renew::edit(&run.fleet, |raw| {
        let answers = raw["train_answers"].as_object_mut().unwrap();
        assert!(answers.remove(&first.env.id).is_some());
        raw["train_jobs"][&first.env.id]["until"] = json!(until);
        raw["train_sent"]["train_jobs"][&first.env.id]["until"] = json!(until);
    })
    .await?;
    let run = run.restarted().await?;
    caught_up(&run).await?;
    let key = build_of(&first);
    Ok((run, first, key))
}

/// A gate that somebody else asked for under the same ID, on another base.
fn other(job: &Message) -> Message {
    let mut other = job.clone();
    other.env.id = "another-request".into();
    other.body["base"] = json!("b".repeat(40));
    other
}

/// The builder has this work under its ID, queued.
async fn taken(run: &Run, job: &Message) -> Result<hgl_ai_kit::hub::Revision> {
    let (builder, key) = (run.fleet.hub("builder"), build_of(job));
    let mut build = gate_build_body(job, Some("build-a"))?;
    let row = build.as_object_mut().unwrap();
    for key in ["recipe_rev", "test"] {
        row.remove(key);
    }
    build["started_at"] = json!(utc_stamp(run.fleet.clock.now()));
    build["status"] = json!("queued");
    build["steps"] = json!([]);
    build["asked"] = json!({"request":job.to_json()});
    let errors = hgl_ai_kit::testing::schema::Schemas::built().validate(
        std::path::Path::new("contracts/builder/doc.builder.build.v2.schema.json"),
        &build,
    );
    assert!(errors.is_empty(), "{errors:?}");
    let old = builder.doc_get(&key).await?.unwrap();
    Ok(builder.doc_update(&key, build, old.revision).await?)
}

fn build_of(job: &Message) -> String {
    format!("doc.builder.build.{}", job.body["id"].as_str().unwrap())
}

async fn ends(run: &Run, job: &Message) -> Result<()> {
    let (builder, key) = (run.fleet.hub("builder"), build_of(job));
    let mut doc = builder.doc_get(&key).await?.unwrap();
    doc.value["status"] = json!("stopped");
    builder.doc_update(&key, doc.value, doc.revision).await?;
    Ok(())
}

async fn main_moves(run: &Run) -> Result<String> {
    let ws = &run.fleet.rig.primary;
    let main = with_text(ws, &run.fleet.on(MAIN).await?, "manual", "moved\n").await?;
    let args = ["update-ref", MAIN, &main];
    ws.run_checked(&args, None, None).await?;
    Ok(main)
}

async fn saved_gate(run: &Run) -> Result<Value> {
    let doc = run.fleet.hub("lander").doc_get(KEY).await?.unwrap();
    Ok(doc.value["train_gate"].clone())
}

/// #6588: the builder said that the ID is taken, and that reply was lost.
#[tokio::test]
async fn a_replaced_train_drains_past_a_foreign_build_without_a_saved_reply() -> Result<()> {
    for dropped in [false, true] {
        let (run, first, key) = lost_reply().await?;
        let builder = run.fleet.hub("builder");
        let revision = taken(&run, &other(&first)).await?;
        if dropped {
            stack::leaves(&run, 34).await?;
            let given_up = |hub: &MemoryHub| {
                let last = hub.writes().into_iter().rfind(|w| w.name == ROSTER);
                last.is_some_and(|w| w.value == json!([]))
            };
            run.until(given_up).await?;
            assert!(saved_gate(&run).await?.is_null());
            assert_eq!(gates(&run.hub).len(), 2);
        } else {
            let main = main_moves(&run).await?;
            run.until(|hub| gates(hub).len() == 4).await?;
            let gate = saved_gate(&run).await?;
            assert_eq!(gate["members"][0]["staged"]["main"], main);
            let jobs = stated(&run.hub, GATE).split_off(2);
            assert!(jobs.iter().all(|m| m.body["id"] != first.body["id"]));
            let tree = saved_tip(&run).await?.tree;
            answer_jobs(&run, &jobs, &tree, PASS).await?;
            run.until(landed).await?;
            assert_eq!(landings(&run.hub), [34]);
        }
        assert_eq!(builder.doc_get(&key).await?.unwrap().revision, revision);
        let mark = format!("doc.lander.cancel.{}", first.body["id"].as_str().unwrap());
        assert!(builder.doc_get(&mark).await?.is_none());
        assert!(stated(&run.hub, "req.builder.cancel").is_empty());
        run.running.stop().await?;
    }
    Ok(())
}

/// The train stays as it is, and the other work under the ID ends. That is no end of the
/// train's own request, which is sent again and gets another ID.
#[tokio::test]
async fn the_end_of_a_foreign_build_refuses_nobody_and_the_request_is_sent_again() -> Result<()> {
    for work in [Work::NotRun, Work::BuildFails] {
        let (run, first, key) = lost_reply().await?;
        let (builder, other) = (run.fleet.hub("builder"), other(&first));
        taken(&run, &other).await?;
        let tree = saved_tip(&run).await?.tree;
        answer_jobs(&run, &[other], &tree, work).await?;
        let revision = builder.doc_get(&key).await?.unwrap().revision;
        let old = saved_gate(&run).await?;

        assert!(!run.lander.exercise_train("demo").await?);
        let jobs = stated(&run.hub, GATE);
        assert_eq!(jobs.len(), 3);
        assert_eq!(
            (&jobs[2].env.id, &jobs[2].body),
            (&first.env.id, &first.body)
        );
        run.fleet.clock.advance(seconds(RETRY));
        assert!(!run.lander.exercise_train("demo").await?);
        let jobs = stated(&run.hub, GATE);
        assert_eq!(jobs.len(), 4);
        assert_ne!(jobs[3].body["id"], first.body["id"]);
        assert_eq!(jobs[3].body["platform"], first.body["platform"]);

        assert!(stated(&run.hub, REFUSED).is_empty());
        assert!(stated(&run.hub, "req.builder.cancel").is_empty());
        assert_eq!(saved_gate(&run).await?, old);
        assert_eq!(builder.doc_get(&key).await?.unwrap().revision, revision);
        run.running.stop().await?;
    }
    Ok(())
}

/// A record that does not say whose it is holds the old gate until it does.
#[tokio::test]
async fn a_replaced_train_waits_for_a_record_that_names_no_owner() -> Result<()> {
    let (run, first, key) = lost_reply().await?;
    let builder = run.fleet.hub("builder");
    let mut doc = builder.doc_get(&key).await?.unwrap();
    let asked = doc.value["asked"].take();
    let revision = builder
        .doc_update(&key, doc.value.clone(), doc.revision)
        .await?;
    let old = saved_gate(&run).await?;
    main_moves(&run).await?;
    let why = run.lander.exercise_train("demo").await.unwrap_err();
    let why = format!("{why:#}");
    assert!(why.contains("another request owns train build"), "{why}");
    assert_eq!(saved_gate(&run).await?, old);

    // It was the train's own, and still runs.
    doc.value["asked"] = asked;
    builder.doc_update(&key, doc.value, revision).await?;
    assert!(!run.lander.exercise_train("demo").await?);
    assert_eq!(saved_gate(&run).await?, old);
    assert_eq!(gates(&run.hub).len(), 2);
    ends(&run, &first).await?;
    run.until(|hub| gates(hub).len() == 4).await?;
    assert_ne!(saved_gate(&run).await?, old);
    run.running.stop().await?;
    Ok(())
}

/// No record says that the request came. It can still come until its time is over, and also
/// while the lander shuts the door on it.
#[tokio::test]
async fn a_replaced_train_waits_for_its_own_work_that_is_taken_late() -> Result<()> {
    let (run, first, key) = lost_reply().await?;
    let builder = run.fleet.hub("builder");
    let doc = builder.doc_get(&key).await?.unwrap();
    builder.doc_delete(&key, doc.revision).await?;
    let old = saved_gate(&run).await?;
    main_moves(&run).await?;
    let mark = format!("doc.lander.cancel.{}", first.body["id"].as_str().unwrap());
    assert!(!run.lander.exercise_train("demo").await?);
    assert_eq!(saved_gate(&run).await?, old);
    assert!(builder.doc_get(&mark).await?.is_none());

    let run = run.restarted().await?;
    caught_up(&run).await?;
    {
        let mut look = pin!(run.lander.exercise_train("demo"));
        let point = format!("create:{mark}");
        let door = held_at(&run.hub, look.as_mut(), &point, |_| true).await;
        builder.doc_create(&key, doc.value).await?;
        door.open();
        assert!(!look.await?);
    }
    assert_eq!(saved_gate(&run).await?, old);
    assert!(!run.lander.exercise_train("demo").await?);
    assert_eq!(saved_gate(&run).await?, old);
    assert_eq!(gates(&run.hub).len(), 2);
    ends(&run, &first).await?;
    run.until(|hub| gates(hub).len() == 4).await?;
    assert_ne!(saved_gate(&run).await?, old);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn isolation_runs_the_next_probe_before_waiting_and_honours_a_pause() -> Result<()> {
    for pause in [false, true] {
        let (run, _) = repository(&["src/a", "src/b"], 2).await?;
        enable(&run, 16, 4)?;
        idle(&run).await;
        let tip = saved_tip(&run).await?;
        answer_tip(&run, &tip, Work::BuildFails).await?;
        if pause {
            let drain = run.hub.gate("newest:doc.builder.build.");
            let change = async {
                drain.reached().await;
                enable(&run, 0, 4).unwrap();
                drain.open();
            };
            tokio::join!(idle(&run), change);
        } else {
            idle(&run).await;
        }
        let doc = run.fleet.hub("lander").doc_get(KEY).await?.unwrap();
        assert_eq!(doc.value["train_gate"]["search"].is_object(), !pause);
        assert_eq!(gates(&run.hub).len(), if pause { 2 } else { 3 });
        assert!(stated(&run.hub, REFUSED).is_empty());
        if pause {
            idle(&run).await;
            let doc = run.fleet.hub("lander").doc_get(KEY).await?.unwrap();
            assert!(doc.value["train_gate"].is_null());
            let run = run.restarted().await?;
            enable(&run, 16, 4)?;
            idle(&run).await;
            let jobs = stated(&run.hub, GATE);
            assert_eq!(jobs.len(), 4);
            for job in &jobs[2..] {
                assert_eq!(job.body["head"], tip.merge);
                let id = &job.body["id"];
                assert!(jobs[..2].iter().all(|old| &old.body["id"] != id));
            }
            answer_jobs(&run, &jobs[2..], &tip.tree, Work::BuildFails).await?;
            idle(&run).await;
            let doc = run.fleet.hub("lander").doc_get(KEY).await?.unwrap();
            let member = &doc.value["train_gate"]["members"][0];
            let first: Staged = serde_json::from_value(member["staged"].clone())?;
            assert_eq!(gates(&run.hub).len(), 5);
            answer_probe(&run, &first, PASS).await?;
            idle(&run).await;
            assert_eq!(stated(&run.hub, REFUSED)[0].body["request"], "land-35");
            let jobs = stated(&run.hub, GATE);
            assert_eq!(jobs.len(), 7);
            answer_jobs(&run, &jobs[5..], &first.tree, PASS).await?;
            run.until(landed).await?;
            assert_eq!(landings(&run.hub), [34]);
            run.running.stop().await?;
        } else {
            run.running.stop().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn pausing_during_the_send_fence_leaves_no_unsent_job_to_drain() -> Result<()> {
    let (run, _) = repository(&["src/a"], 1).await?;
    enable(&run, 16, 4)?;
    let roster = run.hub.gate(&format!("create:{ROSTER}"));
    let pause = async {
        roster.reached().await;
        // Save the gate, refresh the lease, then save the send.
        let [gate, refresh, send] = [(); 3].map(|()| run.hub.gate(&format!("wrote:{KEY}")));
        gate.open();
        refresh.open();
        roster.open();
        send.reached().await;
        let hub = run.fleet.hub("lander");
        assert!(hub.doc_get(KEY).await.unwrap().unwrap().value["train_sent"].is_object());
        enable(&run, 0, 4).unwrap();
        send.open();
    };
    tokio::join!(idle(&run), pause);
    let hub = run.fleet.hub("lander");
    assert!(hub.doc_get(KEY).await?.unwrap().value["train_sent"].is_null());
    idle(&run).await;
    assert_eq!(hub.doc_get(ROSTER).await?.unwrap().value, json!([]));
    assert!(hub.doc_keys("doc.lander.cancel.").await?.is_empty());
    assert!(gates(&run.hub).is_empty());
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn draining_shows_an_unrecorded_hand_merge() -> Result<()> {
    let (run, _) = repository(&["src/a"], 1).await?;
    enable(&run, 16, 4)?;
    idle(&run).await;
    enable(&run, 0, 4)?;
    super::super::super::follow::told(&run.fleet, "pr-36", 36, &"e".repeat(40), &"d".repeat(40))
        .await?;
    caught_up(&run).await?;
    idle(&run).await;
    let shown = health(&run.fleet).await?;
    assert!(shown.contains("the merge of #36 is not on main"), "{shown}");
    assert!(saved_tip(&run).await.is_ok());
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_front_refusal_and_a_withdrawn_gate_each_continue_without_a_clock_tick() -> Result<()> {
    withdrawn_gate(false).await
}

#[tokio::test]
async fn an_unseen_fork_cannot_keep_a_fully_retargeted_gate_in_the_roster() -> Result<()> {
    withdrawn_gate(true).await
}

async fn withdrawn_gate(retarget: bool) -> Result<()> {
    let (run, _) = repository(&["src/a", "src/b"], 2).await?;
    observe_pull(&run, 35).await?;
    enable(&run, 16, 1)?;
    let rig = &run.fleet.rig;
    let other = with_text(&rig.primary, &rig.staged.main, "src/a", "other\n").await?;
    rig.primary
        .run_checked(&["update-ref", "refs/pull/34/head", &other], None, None)
        .await?;
    idle(&run).await;
    assert_eq!(stated(&run.hub, REFUSED).len(), 1);
    assert_eq!(saved_tip(&run).await?.pr, 35);
    assert_eq!(gates(&run.hub).len(), 2);
    if retarget {
        let hooks = rig.primary.path().join("hooks");
        std::fs::write(hooks.join("retargeted-35"), "")?;
        base_edit(&run, 35).await?;
    } else {
        stack::leaves(&run, 35).await?;
    }
    missing_fork(&run).await?;
    idle(&run).await;
    let shown = health(&run.fleet).await?;
    assert!(shown.contains("the visit of #36 is not known"), "{shown}");
    let hub = run.fleet.hub("lander");
    assert_eq!(hub.doc_get(ROSTER).await?.unwrap().value, json!(["demo"]));
    let builder = run.fleet.hub("builder");
    for m in stated(&run.hub, GATE) {
        let key = format!("doc.builder.build.{}", m.body["id"].as_str().unwrap());
        let mut job = builder.doc_get(&key).await?.unwrap();
        job.value["status"] = json!("stopped");
        builder.doc_update(&key, job.value, job.revision).await?;
    }
    idle(&run).await;
    assert!(hub.doc_get(KEY).await?.unwrap().value["train_gate"].is_null());
    assert_eq!(hub.doc_get(ROSTER).await?.unwrap().value, json!([]));
    assert_eq!(gates(&run.hub).len(), 2);
    assert!(attempts(&run.fleet.rig.primary).is_empty());
    run.running.stop().await?;
    Ok(())
}
