//! Real Git and the dispatch journal, with played builder, tester and forge.
use super::super::super::queue_renew::{held_at, last_of};
use super::live::{ROSTER, enable, idle, saved_tip};
use super::*;
use hgl_ai_lander::past::AskedOn;

async fn queue(files: &[&str], batch: u32) -> Result<Run> {
    let mut rig =
        super::super::super::repository::change_with(TESTS, "", None, &["tests.toml"]).await?;
    let ws = &rig.primary;
    let base = &rig.staged.main;
    let head = with_text(ws, base, "tests.toml", &format!("{TESTS}\n# revised\n")).await?;
    for name in [SOURCE, "refs/pull/34/head"] {
        ws.run_checked(&["update-ref", name, &head], None, None)
            .await?;
    }
    rig.staged = rig.remote.stage(34, base, &head, Time::UNIX_EPOCH).await?;
    let (run, _) = repository_rig(rig, files, files.len(), Work::Slow("repository"), None).await?;
    enable(&run, batch, 4)?;
    Ok(run)
}

async fn ordinary(others: usize, batch: u32) -> Result<Run> {
    let paths: Vec<_> = (0..others).map(|n| format!("src/{n}")).collect();
    let files: Vec<_> = std::iter::once("tests.toml")
        .chain(paths.iter().map(String::as_str))
        .collect();
    queue(&files, batch).await
}

async fn gate(run: &Run, prs: &[u64]) -> Result<Staged> {
    idle(run).await;
    let doc = run.fleet.hub("lander").doc_get(KEY).await?.unwrap();
    let members = doc.value["train_gate"]["members"].as_array().unwrap();
    let actual: Vec<_> = members
        .iter()
        .map(|m| m["staged"]["pr"].as_u64().unwrap())
        .collect();
    assert_eq!(actual, prs);
    let base = run.fleet.on(MAIN).await?;
    assert_eq!(members[0]["staged"]["main"], base);
    let tip = saved_tip(run).await?;
    let tests = run
        .fleet
        .rig
        .primary
        .texts(&[format!("{}:tests.toml", tip.merge)])
        .await?;
    assert_eq!(
        tests[0].as_ref().unwrap().contains("# revised"),
        prs == [34]
    );
    Ok(tip)
}

#[tokio::test]
async fn a_recipe_limit_changed_during_the_batch_read_releases_the_place() -> Result<()> {
    let run = ordinary(4, 2).await?;
    {
        let mut round = std::pin::pin!(idle(&run));
        let reading = held_at(&run.hub, round.as_mut(), "get:doc.rules.rules", |hub| {
            last_of(hub, ROSTER) == json!(["demo"])
        })
        .await;
        // The edit was going to wait behind two others. Now it goes first.
        run.fleet.figures(&format!(
            "batch=2\ntrains=4\nrecipe_min_others=5\nretry_seconds={RETRY}\nlease_seconds={}",
            3 * RETRY
        ))?;
        reading.open();
        round.await;
    }
    assert_eq!(last_of(&run.hub, ROSTER), json!([]));
    assert!(last_of(&run.hub, KEY)["train_gate"].is_null());
    assert!(gates(&run.hub).is_empty());
    gate(&run, &[34]).await?;
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_recipe_first_in_line_with_seventeen_behind_it_waits_for_one_train() -> Result<()> {
    let run = ordinary(17, 16).await?;
    let first: Vec<_> = (35..=50).collect();
    let tip = gate(&run, &first).await?;
    let status = told(&run.hub, 34).pop().unwrap();
    assert!(
        row(&status, 5)
            .1
            .contains("fewer than 4 other ready changes or 2 trains")
    );
    pass_tip(&run, &tip).await?;
    gate(&run, &[34]).await?;
    assert_eq!(landings(&run.hub), first);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_recipe_first_in_line_with_three_behind_it_keeps_its_gate() -> Result<()> {
    let run = ordinary(3, 16).await?;
    gate(&run, &[34]).await?;
    run.running.stop().await?;
    Ok(())
}

async fn denied(run: Run, tip: &Staged, waited: u32) -> Result<Run> {
    enable(&run, 2, 0)?;
    pass_tip(&run, tip).await?;
    idle(&run).await;
    let doc = run.fleet.hub("lander").doc_get(KEY).await?.unwrap();
    assert!(doc.value["train_gate"].is_null());
    assert_eq!(doc.value["train"][0]["staged"]["pr"], 34);
    assert_eq!(doc.value["train"][0]["recipe_wait"], waited);
    enable(&run, 2, 4)?;
    run.restarted().await
}

#[tokio::test]
async fn a_recipe_gets_its_gate_after_two_landings_even_across_a_restart() -> Result<()> {
    let run = ordinary(8, 2).await?;
    let tip = gate(&run, &[35, 36]).await?;
    let run = denied(run, &tip, 1).await?;
    let next = gate(&run, &[37, 38]).await?;
    let run = run.restarted().await?;
    assert_eq!(gate(&run, &[37, 38]).await?, next);
    let status = told(&run.hub, 34).pop().unwrap();
    assert!(row(&status, 5).1.contains("1 so far"));
    let run = denied(run, &next, 2).await?;
    gate(&run, &[34]).await?;
    assert_eq!(landings(&run.hub), [35, 36, 37, 38]);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn another_edit_and_a_dependency_through_a_conflict_stay_out_of_the_gate() -> Result<()> {
    // #37 conflicts with #36 before it has paths. Its saved predecessor
    // is #34, and #38 rests on #37 despite touching a disjoint file.
    let files = [
        "tests.toml",
        "recipe.toml",
        "src/a",
        "src/a",
        "src/b",
        "src/c",
        "src/d",
        "src/e",
    ];
    let run = queue(&files, 16).await?;
    // Intake holds the dispatch lease. Expire it before seeding the
    // predecessor records, then reopen the service on that journal.
    run.fleet.clock.advance(seconds(600));
    let mut journal = Journal::acquire(run.fleet.hub("lander"), "demo", "first", TTL).await?;
    let edges = [37, 38].into_iter().map(|pr| AskedOn {
        request: format!("land-{pr}"),
        unit: "repository".into(),
        platform: "linux-x86_64".into(),
        main: run.fleet.rig.staged.main.clone(),
        on: vec![if pr == 37 { "land-34" } else { "land-37" }.into()],
        pending: false,
    });
    journal.ask_gates(edges.collect()).await?;
    journal.release().await?;
    let run = run.restarted().await?;
    gate(&run, &[36, 39, 40, 41]).await?;
    assert!(
        row(told(&run.hub, 37).last().unwrap(), 6)
            .1
            .contains("conflicts with #36")
    );
    assert!(
        row(told(&run.hub, 38).last().unwrap(), 9)
            .1
            .contains("predecessor")
    );
    run.running.stop().await?;
    Ok(())
}
