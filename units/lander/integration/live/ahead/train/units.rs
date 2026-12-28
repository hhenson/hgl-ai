//! A repository with units, on the same rig as the single gates of its units.
use super::*;
use std::collections::BTreeSet;

const FILES: [&str; 6] = [
    "units/demo/src/a",
    "units/next/src/a",
    "units/builder/src/a",
    "units/checks/src/a",
    "units/demo/src/b",
    "units/next/src/b",
];

async fn saved(run: &Run) -> Result<Value> {
    let doc = run.fleet.hub("lander").doc_get(KEY).await?;
    Ok(doc.unwrap().value)
}

fn prs(members: &Value) -> Vec<u64> {
    let members = members.as_array().unwrap().iter();
    members
        .map(|m| m["staged"]["pr"].as_u64().unwrap())
        .collect()
}

fn units(status: &Message) -> Vec<&str> {
    let units = status.body["units"].as_array().unwrap().iter();
    units.map(|u| u["unit"].as_str().unwrap()).collect()
}

/// The gate is what the journal pinned on the look before, not a copy of the test's.
#[tokio::test]
async fn asks_after_the_gate_is_pinned_wait_for_the_next_train() -> Result<()> {
    let rig = rig_with(&CHECKS, &[(FILES[0], "2\n")]).await?;
    let set = set_up(rig, Work::Silent, 6).await?;
    let (run, later) = split_asks(set, &FILES, "", 3, None).await?;
    caught_up(&run).await?;
    let main = run.fleet.on(MAIN).await?;
    let first = run.lander.preview_unit_plan("demo").await?;
    let ids = |plan: &[(u64, Draft)]| -> Vec<_> {
        plan.iter()
            .map(|(rev, job)| (*rev, job.id.clone().unwrap(), job.body.clone()))
            .collect()
    };
    let named: Vec<_> = first.iter().map(|(_, job)| &job.body["unit"]).collect();
    assert_eq!(named, ["demo", "next", "builder"]);
    let pinned = saved(&run).await?;
    assert_eq!(prs(&pinned["train_gate"]["members"]), [34, 35, 36]);

    for ask in later {
        let reply = run.fleet.ask("coordinator", ask).await?;
        assert_eq!(reply.state, Said::Accepted);
    }
    caught_up(&run).await?;
    let second = run.lander.preview_unit_plan("demo").await?;
    assert_eq!(ids(&second), ids(&first));
    let grown = saved(&run).await?;
    assert_eq!(grown["train_gate"], pinned["train_gate"]);
    assert_eq!(prs(&grown["train"]), [34, 35, 36, 37, 38, 39]);
    for (i, unit) in ["demo", "next", "builder"].into_iter().enumerate() {
        let status = told(&run.hub, 34 + i as u64).pop().unwrap();
        assert_eq!(units(&status), ["demo", "next", "builder"]);
        assert_eq!(row(&status, 5), ("missing", "waiting for the train gate"));
        assert_eq!(grown["train"][i]["targets"][0]["unit"], unit);
    }
    for (i, unit) in ["checks", "demo", "next"].into_iter().enumerate() {
        let status = told(&run.hub, 37 + i as u64).pop().unwrap();
        assert_eq!(units(&status), [unit]);
        let wait = "waiting for the preceding train to land";
        assert_eq!(row(&status, 5), ("missing", wait));
        let place = format!("next train member {} of 3 on ", i + 1);
        assert!(row(&status, 9).1.starts_with(&place), "{status:?}");
    }
    // What the preview does not do.
    assert!(gates(&run.hub).is_empty());
    assert!(landings(&run.hub).is_empty());
    assert!(attempts(&run.fleet.rig.primary).is_empty());
    assert_eq!(run.fleet.on(MAIN).await?, main);
    run.running.stop().await?;
    Ok(())
}

const THREE: [&str; 3] = ["demo", "next", "builder"];

/// One pull request for each of the first files, from 34 on.
async fn unit_train(count: usize, work: Work) -> Result<Run> {
    let rig = rig_with(&CHECKS, &[(FILES[0], "2\n")]).await?;
    let set = set_up(rig, work, 6).await?;
    let (run, _) = split_asks(set, &FILES[..count], "", count, None).await?;
    caught_up(&run).await?;
    Ok(run)
}

fn asked_for(jobs: &[Message]) -> Vec<&str> {
    jobs.iter().map(|m| str_of(m, "unit")).collect()
}

/// The one push of these pull requests has a v4 mark with every pair of its gate.
async fn landed_by_v4(run: &Run, first: &[Staged], prs: &[u64], units: &[&str]) -> Result<()> {
    let sent = attempts(&run.fleet.rig.primary);
    let [mark] = &sent[..] else {
        panic!("{} pushes", sent.len());
    };
    let tip = &first.last().unwrap().merge;
    assert_eq!((&mark["v"], &mark["land"]["tip"]), (&json!(4), &json!(tip)));
    assert_eq!(mark["land"]["base"], first[0].main);
    let members = mark["land"]["members"].as_array().unwrap().iter();
    let members: Vec<_> = members.map(|m| m["pr"].as_u64().unwrap()).collect();
    assert_eq!(members, prs);
    let place = |kind: &str, unit: &str| {
        let all = stated(&run.hub, kind).into_iter();
        let mut of = all.filter(|m| m.body["unit"] == unit && m.body["head"] == **tip);
        of.next_back().unwrap().place.seq
    };
    let gate: Vec<_> = units
        .iter()
        .map(|unit| {
            json!({
                "unit":unit,
                "platform":"linux-x86_64",
                "build":place("evt.builder.built", unit),
                "verdict":place("evt.tester.verdict", unit)
            })
        })
        .collect();
    assert_eq!(mark["land"]["gate"], json!(gate));
    // Each record behind the proof is bound at its revision.
    let builder = run.fleet.hub("builder");
    for build in stated(&run.hub, "evt.builder.built") {
        if build.body["head"] != **tip {
            continue;
        }
        let id = str_of(&build, "id");
        let doc = builder.doc_get(&format!("doc.builder.build.{id}")).await?;
        let subject = format!("$KV.doc_builder.build.{id}");
        let bounds = mark["land"]["evidence"]["hub"].as_array().unwrap();
        let bound = bounds.iter().find(|b| b["subject"] == subject).unwrap();
        assert_eq!(bound["after"], doc.unwrap().revision.0);
    }
    assert_eq!(landings(&run.hub), prs);
    let landed = stated(&run.hub, LANDED);
    for ((event, member), unit) in landed.iter().zip(first).zip(units) {
        assert_eq!(event.body["merge"]["merge_commit"], member.merge);
        assert_eq!(event.body["merge"]["resulting_main"], **tip);
        let deployed = json!([{"unit":unit,"platforms":["linux-x86_64"]}]);
        assert_eq!(event.body["units"], deployed);
    }
    assert_eq!(run.fleet.on(MAIN).await?, *tip);
    Ok(())
}

#[tokio::test]
async fn a_train_of_one_or_of_three_units_lands_by_one_v4_mark() -> Result<()> {
    for count in [1, 3] {
        let units = &THREE[..count];
        let run = unit_train(count, Work::Silent).await?;
        let (members, passed) = run.lander.preview_train_gate("demo").await?;
        assert_eq!((members.len(), passed), (count, false));
        let tip = members.last().unwrap();
        let jobs = stated(&run.hub, GATE);
        assert_eq!(asked_for(&jobs), units);
        let kept = saved(&run).await?;
        assert_eq!(kept["train_jobs"].as_object().unwrap().len(), count);
        for job in &jobs {
            assert_eq!(job.body["head"], tip.merge);
            assert_eq!(
                (&job.body["base"], &job.body["full"]),
                (&json!(members[0].main), &json!(true))
            );
            assert_eq!(kept["train_jobs"][&job.env.id]["unit"], job.body["unit"]);
        }
        // Accepted, so the next look sends nothing.
        run.lander.preview_train_gate("demo").await?;
        assert_eq!(stated(&run.hub, GATE).len(), count);

        answer_jobs(&run, &jobs[1..], &tip.tree, Work::Pass).await?;
        assert!(!run.lander.exercise_train("demo").await?);
        assert!(attempts(&run.fleet.rig.primary).is_empty());
        answer_jobs(&run, &jobs[..1], &tip.tree, Work::Pass).await?;
        assert!(run.lander.exercise_train("demo").await?);
        let prs: Vec<_> = members.iter().map(|m| m.pr).collect();
        landed_by_v4(&run, &members, &prs, units).await?;
        assert_eq!(stated(&run.hub, GATE).len(), count);
        run.running.stop().await?;
    }
    Ok(())
}

/// A pass of the ordinary gate, whose record does not say that its tests were whole.
#[tokio::test]
async fn a_pass_that_forge_would_refuse_lands_nothing_and_line_5_says_why() -> Result<()> {
    let run = unit_train(3, Work::Silent).await?;
    let (members, _) = run.lander.preview_train_gate("demo").await?;
    let jobs = stated(&run.hub, GATE);
    answer_jobs(&run, &jobs, &members[2].tree, Work::Pass).await?;
    let builder = run.fleet.hub("builder");
    let key = format!("doc.builder.build.{}", str_of(&jobs[2], "id"));
    let whole = builder.doc_get(&key).await?.unwrap();
    let mut partial = whole.value.clone();
    partial.as_object_mut().unwrap().remove("test");
    let revision = builder.doc_update(&key, partial, whole.revision).await?;
    assert!(!run.lander.exercise_train("demo").await?);
    let status = told(&run.hub, 34).pop().unwrap();
    let why = row(&status, 5).1;
    assert!(why.contains("does not cover the whole gate"), "{why}");
    assert!(attempts(&run.fleet.rig.primary).is_empty());

    builder.doc_update(&key, whole.value, revision).await?;
    let places = run.lander.preview_unit_proof("demo").await?.unwrap();
    let of = |kind| stated(&run.hub, kind).into_iter().map(|m| m.place.seq);
    let expected: Vec<_> = of("evt.builder.built")
        .zip(of("evt.tester.verdict"))
        .collect();
    assert_eq!(places, expected);
    assert!(attempts(&run.fleet.rig.primary).is_empty());
    assert!(run.lander.exercise_train("demo").await?);
    landed_by_v4(&run, &members, &[34, 35, 36], &THREE).await?;
    assert_eq!(stated(&run.hub, GATE).len(), 3);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_failed_unit_is_named_and_holds_the_train_until_its_member_is_dropped() -> Result<()> {
    for work in [Work::BuildFails, Work::TestsFail, Work::NotRun] {
        // The builder records the build of `next` and does not end it. The others pass.
        let run = unit_train(3, Work::Slow("next")).await?;
        let (first, _) = run.lander.preview_train_gate("demo").await?;
        let jobs = stated(&run.hub, GATE);
        answer_jobs(&run, &jobs[1..2], &first[2].tree, work).await?;
        if work == Work::NotRun {
            let builder = run.fleet.hub("builder");
            let key = format!("doc.builder.build.{}", str_of(&jobs[1], "id"));
            let mut doc = builder.doc_get(&key).await?.unwrap();
            doc.value["status"] = json!("not-run");
            builder.doc_update(&key, doc.value, doc.revision).await?;
        }
        let run = run.restarted().await?;
        caught_up(&run).await?;
        for _ in 0..2 {
            assert!(!run.lander.exercise_train("demo").await?);
            for pr in 34..37 {
                let status = told(&run.hub, pr).pop().unwrap();
                let (word, why) = row(&status, 5);
                assert_eq!(word, "missing");
                assert!(why.contains("next linux-x86_64: "), "{why}");
                assert_eq!(why.contains("not run"), work == Work::NotRun, "{why}");
                assert_eq!(why.contains("failed: "), work != Work::NotRun, "{why}");
            }
        }
        assert_eq!(stated(&run.hub, GATE).len(), 3);
        assert_eq!(run.fleet.asks().await?.as_array().unwrap().len(), 3);
        assert!(stated(&run.hub, REFUSED).is_empty());
        assert!(attempts(&run.fleet.rig.primary).is_empty());

        stack::leaves(&run, 35).await?;
        let run = run.restarted().await?;
        caught_up(&run).await?;
        let (rest, passed) = run.lander.preview_train_gate("demo").await?;
        let prs: Vec<_> = rest.iter().map(|m| m.pr).collect();
        assert_eq!((&prs[..], passed), (&[34, 36][..], false));
        let again = stated(&run.hub, GATE).split_off(3);
        assert_eq!(asked_for(&again), ["demo", "builder"]);
        caught_up(&run).await?;
        assert!(run.lander.exercise_train("demo").await?);
        landed_by_v4(&run, &rest, &prs, &["demo", "builder"]).await?;
        run.running.stop().await?;
    }
    Ok(())
}

/// Drop the look as a crash would, right after it wrote this to the dispatch document.
async fn cut(run: &Run, wrote: impl Fn(&Value) -> bool) -> Result<()> {
    let point = format!("wrote:{KEY}");
    let reached = async {
        let mut write = run.hub.gate(&point);
        loop {
            write.reached().await;
            if wrote(&saved(run).await?) {
                return anyhow::Ok(());
            }
            let next = run.hub.gate(&point);
            write.open();
            write = next;
        }
    };
    tokio::select! {
        done = reached => done,
        ended = run.lander.exercise_train("demo") => panic!("not cut: {ended:?}"),
    }
}

#[tokio::test]
async fn a_restart_repeats_neither_a_send_nor_a_decision() -> Result<()> {
    let run = unit_train(3, Work::Silent).await?;
    cut(&run, |doc| doc["train_sent"].is_object()).await?;
    assert!(gates(&run.hub).is_empty());
    let before = saved(&run).await?;
    let run = run.restarted().await?;
    caught_up(&run).await?;
    let (members, _) = run.lander.preview_train_gate("demo").await?;
    let jobs = stated(&run.hub, GATE);
    assert_eq!(asked_for(&jobs), THREE);
    let sent: BTreeSet<_> = jobs.iter().map(|m| m.env.id.as_str()).collect();
    let planned = before["train_jobs"].as_object().unwrap().keys();
    assert!(planned.map(String::as_str).eq(sent));
    assert_eq!(saved(&run).await?["train_gate"], before["train_gate"]);

    // The decision is saved and not pushed. The successor fences it and decides again.
    answer_jobs(&run, &jobs, &members[2].tree, Work::Pass).await?;
    cut(&run, |doc| doc["attempt"].is_object()).await?;
    assert!(attempts(&run.fleet.rig.primary).is_empty());
    let main = &members[0].main;
    assert_eq!(run.fleet.on(MAIN).await?, *main);
    let run = run.restarted().await?;
    caught_up(&run).await?;
    assert!(run.lander.exercise_train("demo").await?);
    landed_by_v4(&run, &members, &[34, 35, 36], &THREE).await?;
    assert_eq!(stated(&run.hub, GATE).len(), 3);
    run.running.stop().await?;
    Ok(())
}

/// The list in the settings alone switches it on.
#[tokio::test]
async fn the_service_sends_retries_and_lands_the_train_of_a_listed_repository() -> Result<()> {
    let run = unit_train(3, Work::Once("no room")).await?;
    live::enable(&run, 16, 4)?;
    run.until(|h| landings(h).len() == 3).await?;
    let sent = attempts(&run.fleet.rig.primary);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["v"], 4);
    assert_eq!(sent[0]["land"]["members"].as_array().unwrap().len(), 3);
    assert_eq!(landings(&run.hub), [34, 35, 36]);
    let jobs = stated(&run.hub, GATE);
    let mut units = asked_for(&jobs);
    units.sort_unstable();
    units.dedup();
    assert_eq!(units, ["builder", "demo", "next"]);
    assert_eq!(jobs.len(), 4);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

fn str_of<'a>(m: &'a Message, key: &str) -> &'a str {
    m.body[key].as_str().unwrap()
}
