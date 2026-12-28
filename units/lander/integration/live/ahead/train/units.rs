//! A repository with units, on the same rig as the single gates of its units.
use super::*;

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
