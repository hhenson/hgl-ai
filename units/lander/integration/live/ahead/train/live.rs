//! Select trains through the normal service loop and live host settings.
use super::*;

const ROSTER: &str = "doc.lander.trains";

fn enable(run: &Run, batch: u32, trains: u32) -> Result<()> {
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
async fn normal_loop_limits_the_batch_and_waits_for_a_place() -> Result<()> {
    let work = Work::Planned(TESTS, &[("unit", false)]);
    let (run, _) = repository_play(TESTS, &["src/a", "src/b", "src/c"], 3, work).await?;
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

#[tokio::test]
async fn pause_after_restart_drains_before_releasing_the_repository() -> Result<()> {
    let (run, _) = repository(&["src/a", "src/b"], 2).await?;
    enable(&run, 16, 4)?;
    run.until(|h| !told(h, 35).is_empty()).await?;
    let hub = run.fleet.hub("lander");
    let doc = hub.doc_get(KEY).await?.unwrap().value;
    let tip: Staged = serde_json::from_value(doc["train_gate"]["members"][1]["staged"].clone())?;
    assert_eq!(hub.doc_get(ROSTER).await?.unwrap().value, json!(["demo"]));
    enable(&run, 0, 4)?;
    let run = run.restarted().await?;
    let pending = run.idle.notified();
    tokio::select! {
        () = pending => {}
        ended = run.lander.work() => panic!("{ended:?}"),
    }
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
    super::super::super::queue_renew::edit(&run.fleet, |raw| {
        raw["train_answers"][&linux.env.id][1] = json!({"Late":{"again":run.fleet.clock.now()}});
    })
    .await?;
    let run = run.restarted().await?;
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
