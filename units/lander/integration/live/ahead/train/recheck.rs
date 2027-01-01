//! A member changes between the look at it and the forming of its group (#7897).
use super::super::super::queue_renew::held_at;
use super::live::enable;
use super::trial::{
    Upset, forge_list, in_order, main_is_built, pass, pushes, requests, trial, upset,
};
use super::units::{FILES, asked_for};
use super::*;
use std::pin::pin;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    /// Forge has not told of the push yet.
    Head,
    Closed,
    Hold,
    /// The forge's document still has the labels from before.
    HoldToldOnly,
}

async fn changes(run: &Run, change: Change) -> Result<()> {
    match change {
        Change::Head => {
            let ws = &run.fleet.rig.primary;
            let name = "refs/pull/35/head";
            let old = run.fleet.on(name).await?;
            let head = with_text(ws, &old, FILES[1], "mended\n").await?;
            ws.run_checked(&["update-ref", name, &head], None, None)
                .await?;
        }
        Change::Closed => upset(run, Upset::Closed).await?,
        Change::Hold | Change::HoldToldOnly => {
            let facts = run.fleet.facts().await?;
            let mut hold = crate::risk::pull_labelled(&facts, "hold-35", &["tier-2", "hold"]);
            let about = hold.env.about.as_mut().unwrap();
            about.pr = Some(35);
            about.issue = None;
            about.head = Some(run.fleet.on("refs/pull/35/head").await?);
            if change == Change::Hold {
                run.fleet.publish(&[hold]).await?;
            } else {
                let forge = run.fleet.hub("forge");
                forge.publish(jetstream::draft(&hold)).await?;
            }
            caught_up(run).await?;
        }
    }
    Ok(())
}

/// The change comes once #34 and #35 were looked at, before the look at #36. The group forms
/// in that same pass, without #35 alone, and its gate is the only one.
async fn forms_without(change: Change, why: &str) -> Result<()> {
    let (run, _) = trial(4).await?;
    forge_list(&run, true)?;
    enable(&run, 16, 4)?;
    let base = run.fleet.on(MAIN).await?;
    let old = run.fleet.on("refs/pull/35/head").await?;
    {
        let mut round = pin!(run.lander.exercise_round("demo"));
        let last = "get:doc.forge.risk.demo.36";
        let looking = held_at(&run.hub, round.as_mut(), last, |_| true).await;
        assert!(requests(&run).is_empty());
        changes(&run, change).await?;
        looking.open();
        round.await?;
    }

    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    let members = saved["train_gate"]["members"].as_array().unwrap();
    let members: Vec<Staged> = members
        .iter()
        .map(|m| serde_json::from_value(m["staged"].clone()))
        .collect::<Result<_, _>>()?;
    let prs: Vec<_> = members.iter().map(|m| m.pr).collect();
    assert_eq!(prs, [34, 36, 37], "{change:?}");
    let mut parent = &base;
    for member in &members {
        assert_eq!(member.main, *parent);
        parent = &member.merge;
    }
    let ws = &run.fleet.rig.primary;
    assert!(!ws.is_ancestor(&old, parent).await?);

    let jobs = requests(&run);
    assert_eq!(asked_for(&jobs), ["demo", "builder", "checks"]);
    assert!(jobs.iter().all(|job| job.body["head"] == **parent));
    let status = told(&run.hub, 35).pop().unwrap();
    let said = row(&status, 9).1;
    let left = "left out of the train that formed just now: ";
    assert!(said.starts_with(left) && said.contains(why), "{said}");
    for (pr, n) in [(34, 1), (36, 2), (37, 3)] {
        let status = told(&run.hub, pr).pop().unwrap();
        let place = format!("train member {n} of 3");
        assert!(row(&status, 9).1.starts_with(&place), "{status:?}");
    }

    // The next look finds the same group, so no build is for nothing.
    run.lander.exercise_round("demo").await?;
    assert_eq!(requests(&run).len(), 3, "{change:?}");
    pass(&run, &jobs).await?;
    caught_up(&run).await?;
    run.lander.exercise_round("demo").await?;
    assert_eq!(landings(&run.hub), [34, 36, 37]);
    in_order(&run, &base, &[34, 36, 37]).await?;
    main_is_built(&run, &jobs).await?;
    assert_eq!(pushes(&run), [(4, vec![34, 36, 37])]);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_group_forms_without_a_member_whose_head_moved_since_the_look() -> Result<()> {
    forms_without(Change::Head, "the pull request head moved to").await
}

#[tokio::test]
async fn a_group_forms_without_a_member_that_was_held_since_the_look() -> Result<()> {
    forms_without(Change::Hold, "held by the pull request's label hold").await
}

#[tokio::test]
async fn a_hold_counts_before_the_forge_has_read_the_labels_again() -> Result<()> {
    forms_without(
        Change::HoldToldOnly,
        "held by the pull request's label hold",
    )
    .await
}

#[tokio::test]
async fn a_group_forms_without_a_member_that_was_closed_since_the_look() -> Result<()> {
    forms_without(Change::Closed, "PR closed").await
}
