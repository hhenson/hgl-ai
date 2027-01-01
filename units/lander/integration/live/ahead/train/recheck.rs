//! A member changes between the look at it and the forming of its group (#7897).
use super::super::super::queue_renew::held_at;
use super::flow::flow_needs;
use super::live::enable;
use super::trial::{forge_list, in_order, main_is_built, pass, pushes, requests, trial};
use super::units::{FILES, asked_for};
use super::*;
use hgl_ai_kit::hub::{EVENTS, memory::Gate};
use std::cell::Cell;
use std::pin::pin;

const HELD: &str = "held by the pull request's label hold";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    /// Forge has not told of the push yet.
    Head,
    Closed,
    Hold,
    /// The forge's document still has the labels from before.
    HoldToldOnly,
    /// The event of it is late.
    HoldReadOnly,
    /// The labels are not read again yet, and no event names any.
    Comment,
    NoRisk,
}

fn about(pr: u64, head: Option<String>) -> About {
    About {
        repo: Some("demo".into()),
        pr: Some(pr),
        head,
        ..Default::default()
    }
}

/// The intake stops behind an event of another change, so that it takes none after it.
async fn stop_intake(run: &Run) -> Result<Gate> {
    let forge = run.fleet.hub("forge");
    let next = Place::new(EVENTS, forge.events_tail().await?.seq + 1);
    let gate = run.hub.gate(&format!("ack:{next}"));
    let other = about(99, Some("9".repeat(40)));
    let event = Draft::new("evt.forge.pr", json!({"kind":"pull-request-closed"})).about(other);
    forge.publish(event).await?;
    gate.reached().await;
    Ok(gate)
}

/// The last place that the lander's own index has.
async fn indexed(run: &Run) -> Result<u64> {
    let doc = run.fleet.hub("lander").doc_get(EVIDENCE).await?.unwrap();
    Ok(doc.value["through"].as_u64().unwrap())
}

async fn changes(run: &Run, change: Change, pr: u64) -> Result<()> {
    let name = format!("refs/pull/{pr}/head");
    let head = run.fleet.on(&name).await?;
    let forge = run.fleet.hub("forge");
    match change {
        Change::Head => {
            let ws = &run.fleet.rig.primary;
            let head = with_text(ws, &head, FILES[1], "mended\n").await?;
            ws.run_checked(&["update-ref", &name, &head], None, None)
                .await?;
        }
        Change::Closed => {
            let event = Draft::new("evt.forge.pr", json!({"kind":"pull-request-closed"}));
            forge.publish(event.about(about(pr, Some(head)))).await?;
        }
        Change::Hold | Change::HoldToldOnly => {
            let facts = run.fleet.facts().await?;
            let mut hold = crate::risk::pull_labelled(&facts, "hold-late", &["tier-2", "hold"]);
            hold.env.about = Some(about(pr, Some(head)));
            if change == Change::Hold {
                run.fleet.publish(&[hold]).await?;
            } else {
                forge.publish(jetstream::draft(&hold)).await?;
            }
        }
        Change::HoldReadOnly => {
            run.fleet.adaptor.on_result(|doc| {
                doc["read"]["subjects"][0]["labels"]["names"] = json!(["tier-2", "hold"]);
            });
            run.fleet.adaptor.refresh(pr, &head, None).await?;
            run.fleet.adaptor.on_result(|_| {});
        }
        Change::Comment => {
            let body = json!({"kind":"comment-created","number":pr});
            let event = Draft::new("evt.forge.comment", body);
            forge.publish(event.about(about(pr, None))).await?;
        }
        Change::NoRisk => {
            let key = format!("doc.forge.risk.demo.{pr}");
            let risk = forge.doc_get(&key).await?.unwrap();
            forge.doc_delete(&key, risk.revision).await?;
        }
    }
    Ok(())
}

/// The change comes once #34 and #35 were looked at, before the look at #36. The group forms
/// in that same pass, without #35 alone, and its gate is the only one. The lander's own index
/// has no event of the change by then.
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
        let intake = stop_intake(&run).await?;
        let known = indexed(&run).await?;
        changes(&run, change, 35).await?;
        looking.open();
        round.await?;
        assert_eq!(indexed(&run).await?, known);
        intake.open();
        caught_up(&run).await?;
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
    forms_without(Change::Hold, HELD).await
}

#[tokio::test]
async fn a_hold_counts_before_the_forge_has_read_the_labels_again() -> Result<()> {
    forms_without(Change::HoldToldOnly, HELD).await
}

#[tokio::test]
async fn a_hold_counts_before_its_event_is_there() -> Result<()> {
    forms_without(Change::HoldReadOnly, HELD).await
}

#[tokio::test]
async fn a_group_forms_without_a_member_that_was_closed_since_the_look() -> Result<()> {
    forms_without(Change::Closed, "PR closed").await
}

#[tokio::test]
async fn a_member_whose_labels_are_not_known_now_is_no_part_of_the_group() -> Result<()> {
    forms_without(Change::Comment, "risk evidence is older than EVT").await?;
    forms_without(Change::NoRisk, "the forge has no risk evidence").await
}

/// Under landing rules. The heads of #36 and #37 do not have that of #35, but each changes a
/// path that it changes too. The next look finds the same group.
async fn dependants_leave(change: Change, needs: &[&str]) -> Result<()> {
    let files = ["src/a", "src/b", "src/c", "src/d"];
    let rig = super::super::super::repository::change("", None, &[files[0]]).await?;
    let set = set_up(rig, Work::Queued, 6).await?;
    Fleet::rows(
        set.0.dir.path(),
        "[github.gate.demo.units.repository]\nverdicts=['linux-x86_64']\n",
    )?;
    let (run, _) = split_asks(set, &files, "", 4, Some("src/shared")).await?;
    caught_up(&run).await?;
    enable(&run, 16, 4)?;
    flow_needs(&run, needs).await?;
    {
        let mut round = pin!(run.lander.exercise_round("demo"));
        let last = "get:doc.forge.risk.demo.37";
        let looking = held_at(&run.hub, round.as_mut(), last, |_| true).await;
        changes(&run, change, 35).await?;
        looking.open();
        round.await?;
    }
    caught_up(&run).await?;
    for look in 1..=2 {
        let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
        if needs.contains(&"tested") {
            let members = saved["train_gate"]["members"].as_array().unwrap();
            let prs: Vec<_> = members.iter().map(|m| &m["staged"]["pr"]).collect();
            assert_eq!(prs, [34]);
            assert_eq!(requests(&run).len(), 1);
        } else {
            // It needs no gate, so it lands in the pass that formed it.
            assert_eq!(landings(&run.hub), [34]);
            assert!(requests(&run).is_empty());
        }
        for pr in [36, 37] {
            let waits = &saved["review_wait"]["excluded"][format!("land-{pr}")];
            assert!(waits.as_array().unwrap().contains(&json!("land-35")));
            // A pass that lands tells the others nothing. The next one does.
            if look == 1 && !needs.contains(&"tested") {
                continue;
            }
            let status = told(&run.hub, pr).pop().unwrap();
            let why = "waiting for landing proofs on this change or a predecessor";
            assert_eq!(row(&status, 9).1, why);
        }
        run.lander.exercise_round("demo").await?;
    }
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn what_depends_on_a_member_with_unread_labels_leaves_with_it() -> Result<()> {
    dependants_leave(Change::HoldToldOnly, &["tested", "no-hold"]).await
}

/// No gate of #35 would protect the others.
#[tokio::test]
async fn what_depends_on_a_held_member_without_tests_leaves_with_it() -> Result<()> {
    dependants_leave(Change::Hold, &["no-hold"]).await
}

/// The change comes after the look has read the labels of the only member.
#[tokio::test]
async fn the_only_member_is_told_the_hold_that_left_no_group() -> Result<()> {
    let (run, _) = trial(1).await?;
    forge_list(&run, true)?;
    enable(&run, 16, 4)?;
    {
        let mut round = pin!(run.lander.exercise_round("demo"));
        let reads = Cell::new(0);
        let labels = |_: &MemoryHub| {
            reads.set(reads.get() + 1);
            reads.get() == 2
        };
        let last = "get:doc.forge.risk.demo.34";
        let looking = held_at(&run.hub, round.as_mut(), last, labels).await;
        changes(&run, Change::HoldToldOnly, 34).await?;
        looking.open();
        round.await?;
    }
    assert!(requests(&run).is_empty());
    let status = told(&run.hub, 34).pop().unwrap();
    assert_eq!(row(&status, 7), ("fails", HELD));
    assert!(row(&status, 9).1.contains(HELD));
    run.running.stop().await?;
    Ok(())
}
