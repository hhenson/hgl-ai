//! Real Git and the dispatch journal, with played builder, tester and forge.
use super::live::{enable, idle, saved_tip};
use super::*;

async fn queue(others: usize, batch: u32) -> Result<Run> {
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
    let set = set_up(rig, Work::Slow("repository"), 6).await?;
    Fleet::rows(
        set.0.dir.path(),
        "tiers.2.review_receipt=false\n[github.gate.demo.units.repository]\nverdicts=['linux-x86_64','macos-arm64']\n",
    )?;
    let paths: Vec<_> = (0..others).map(|n| format!("src/{n}")).collect();
    let files: Vec<_> = std::iter::once("tests.toml")
        .chain(paths.iter().map(String::as_str))
        .collect();
    let (run, _) = split_asks(set, &files, "", files.len(), None).await?;
    caught_up(&run).await?;
    enable(&run, batch, 4)?;
    Ok(run)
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

async fn pass(run: &Run, tip: &Staged) -> Result<()> {
    let jobs: Vec<_> = super::trial::requests(run)
        .into_iter()
        .filter(|m| m.body["head"] == tip.merge)
        .collect();
    assert_eq!(jobs.len(), 2);
    answer_jobs(run, &jobs, &tip.tree, PASS).await
}

#[tokio::test]
async fn a_recipe_first_in_line_with_seventeen_behind_it_waits_for_one_train() -> Result<()> {
    let run = queue(17, 16).await?;
    let first: Vec<_> = (35..=50).collect();
    let tip = gate(&run, &first).await?;
    let status = told(&run.hub, 34).pop().unwrap();
    assert!(
        row(&status, 5)
            .1
            .contains("fewer than 4 other ready changes or 2 trains")
    );
    pass(&run, &tip).await?;
    gate(&run, &[34]).await?;
    assert_eq!(landings(&run.hub), first);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_recipe_first_in_line_with_three_behind_it_keeps_its_gate() -> Result<()> {
    let run = queue(3, 16).await?;
    gate(&run, &[34]).await?;
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_recipe_gets_its_gate_after_two_landings_even_across_a_restart() -> Result<()> {
    let run = queue(8, 2).await?;
    let tip = gate(&run, &[35, 36]).await?;
    pass(&run, &tip).await?;
    let next = gate(&run, &[37, 38]).await?;
    let run = run.restarted().await?;
    assert_eq!(gate(&run, &[37, 38]).await?, next);
    let status = told(&run.hub, 34).pop().unwrap();
    assert!(row(&status, 5).1.contains("1 so far"));
    pass(&run, &next).await?;
    gate(&run, &[34]).await?;
    assert_eq!(landings(&run.hub), [35, 36, 37, 38]);
    run.running.stop().await?;
    Ok(())
}
