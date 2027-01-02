//! A member changes between the look at it and the forming of its group (#7897).
use super::super::super::queue_renew::held_at;
use super::flow::flow_needs;
use super::live::{enable, second_below_its_tier, second_told_its_minimum};
use super::trial::{forge_list, in_order, main_is_built, pass, pushes, requests, trial};
use super::units::{FILES, asked_for};
use super::*;
use futures::future::LocalBoxFuture;
use hgl_ai_kit::hub::{EVENTS, memory::Gate};

const HELD: &str = "held by the pull request's label hold";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    /// Forge has not told of the push yet.
    Head,
    Closed,
    /// The pull ref is gone too.
    ClosedNoRef,
    Hold,
    /// The forge's document still has the labels from before.
    HoldToldOnly,
    /// The event of it is late.
    HoldReadOnly,
    /// A label that only keeps a gate from starting.
    Wait,
    /// It bears that label all along, and only now the settings list it.
    Listed,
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

/// Trains, with one pull request read after the other: what a look has of the earlier ones is
/// from before the read at which it is held.
fn one_by_one(run: &Run) -> Result<()> {
    enable(run, 16, 4)?;
    run.fleet.figures(&format!(
        "batch=16\ntrains=4\ntrain_reads=1\nretry_seconds={RETRY}\nlease_seconds={}",
        3 * RETRY
    ))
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

/// Set `wait_labels` in the live settings file.
fn set_wait_labels(run: &Run, labels: &[&str]) -> Result<()> {
    let file = run.fleet.dir.path().join("host.toml");
    let text = std::fs::read_to_string(&file)?;
    let line = format!("wait_labels={labels:?}\n");
    let next = if let Some(at) = text.find("wait_labels=") {
        let end = text[at..].find('\n').map_or(text.len(), |n| at + n + 1);
        format!("{}{line}{}", &text[..at], &text[end..])
    } else {
        text.replacen("[lander]\n", &format!("[lander]\n{line}"), 1)
    };
    Ok(std::fs::write(file, next)?)
}

/// The label `later` only delays a start from here on.
fn lists_later(run: &Run) -> Result<()> {
    set_wait_labels(run, &["later"])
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
        Change::Closed | Change::ClosedNoRef => {
            let event = Draft::new("evt.forge.pr", json!({"kind":"pull-request-closed"}));
            forge.publish(event.about(about(pr, Some(head)))).await?;
            if change == Change::ClosedNoRef {
                let ws = &run.fleet.rig.primary;
                ws.run_checked(&["update-ref", "-d", &name], None, None)
                    .await?;
            }
        }
        Change::Hold | Change::HoldToldOnly | Change::Wait => {
            let facts = run.fleet.facts().await?;
            let name = if change == Change::Wait {
                "later"
            } else {
                "hold"
            };
            let mut hold = crate::risk::pull_labelled(&facts, "hold-late", &["tier-2", name]);
            hold.env.about = Some(about(pr, Some(head)));
            if change != Change::HoldToldOnly {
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
        Change::Listed => lists_later(run)?,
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
/// Its future is made here, as the stack of a test is small.
#[inline(never)]
fn forms_without(change: Change, why: &'static str) -> LocalBoxFuture<'static, Result<()>> {
    Box::pin(formed_without(change, why))
}

async fn formed_without(change: Change, why: &str) -> Result<()> {
    let (run, _) = trial(4).await?;
    forge_list(&run, true)?;
    one_by_one(&run)?;
    if change == Change::Listed {
        changes(&run, Change::Wait, 35).await?;
        caught_up(&run).await?;
    } else {
        lists_later(&run)?;
    }
    let base = run.fleet.on(MAIN).await?;
    let old = run.fleet.on("refs/pull/35/head").await?;
    {
        let mut round = Box::pin(run.lander.exercise_round("demo"));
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
async fn a_group_forms_without_a_member_that_may_start_no_gate_since_the_look() -> Result<()> {
    forms_without(Change::Wait, "no new gate under the label later").await
}

/// hgl-ai#8630: no event and no new document tells of it.
#[tokio::test]
async fn a_group_forms_without_a_member_whose_label_is_listed_since_the_look() -> Result<()> {
    forms_without(Change::Listed, "no new gate under the label later").await
}

/// hgl-ai#8630: the members were read again by then, so this pass saves no group.
#[tokio::test]
async fn no_group_is_saved_once_the_listed_labels_changed_after_the_last_read() -> Result<()> {
    let (run, _) = trial(4).await?;
    forge_list(&run, true)?;
    one_by_one(&run)?;
    changes(&run, Change::Wait, 35).await?;
    caught_up(&run).await?;
    {
        let mut round = Box::pin(run.lander.exercise_round("demo"));
        let place = "get:doc.lander.trains";
        let saving = held_at(&run.hub, round.as_mut(), place, |_| true).await;
        changes(&run, Change::Listed, 35).await?;
        saving.open();
        let why = round.await.unwrap_err();
        assert!(
            format!("{why:#}").contains("train admission changed"),
            "{why:#}"
        );
    }
    assert!(requests(&run).is_empty());
    run.lander.exercise_round("demo").await?;
    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    let members = saved["train_gate"]["members"].as_array().unwrap();
    let prs: Vec<_> = members.iter().map(|m| &m["staged"]["pr"]).collect();
    assert_eq!(prs, [34, 36, 37]);
    run.running.stop().await?;
    Ok(())
}

/// hgl-ai#8630: a member judged again after an earlier one left uses the live label lists.
#[tokio::test]
async fn readmit_uses_the_live_label_lists_after_an_earlier_member_leaves() -> Result<()> {
    let (run, _) = trial(3).await?;
    forge_list(&run, true)?;
    one_by_one(&run)?;
    lists_later(&run)?;
    {
        let mut round = Box::pin(run.lander.exercise_round("demo"));
        let last = "get:doc.forge.risk.demo.36";
        let looking = held_at(&run.hub, round.as_mut(), last, |_| true).await;
        changes(&run, Change::Closed, 34).await?;
        changes(&run, Change::Wait, 35).await?;
        set_wait_labels(&run, &[])?;
        looking.open();
        round.await?;
    }
    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    let members = saved["train_gate"]["members"].as_array().unwrap();
    let prs: Vec<_> = members.iter().map(|m| &m["staged"]["pr"]).collect();
    assert_eq!(prs, [35, 36]);
    run.running.stop().await?;
    Ok(())
}

/// hgl-ai#8630: a label unlisted during the first recheck and listed again before the next still
/// excludes a member that was readmitted in between.
#[tokio::test]
async fn a_relisted_wait_label_across_recheck_passes_excludes_a_readmitted_member() -> Result<()> {
    let (run, _) = trial(3).await?;
    forge_list(&run, true)?;
    one_by_one(&run)?;
    lists_later(&run)?;
    {
        let mut round = Box::pin(run.lander.exercise_round("demo"));
        let last = "get:doc.forge.risk.demo.36";
        let looking = held_at(&run.hub, round.as_mut(), last, |_| true).await;
        changes(&run, Change::Closed, 34).await?;
        changes(&run, Change::Wait, 35).await?;
        set_wait_labels(&run, &[])?;
        looking.open();
        // Wait for pass 1's reread of #36, then hold pass 1's readmit of #36 (after #35 was
        // readmitted under the empty list, before pass 2's reread).
        let pass1_reread = held_at(&run.hub, round.as_mut(), last, |_| true).await;
        pass1_reread.open();
        let pass1_readmit = held_at(&run.hub, round.as_mut(), last, |_| true).await;
        lists_later(&run)?;
        pass1_readmit.open();
        round.await?;
    }
    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    let members = saved["train_gate"]["members"].as_array().unwrap();
    let prs: Vec<_> = members.iter().map(|m| &m["staged"]["pr"]).collect();
    assert_eq!(prs, [36]);
    let status = told(&run.hub, 35).pop().unwrap();
    let said = row(&status, 9).1;
    assert!(
        said.starts_with("left out of the train that formed just now: ")
            && said.contains("no new gate under the label later"),
        "{said}"
    );
    run.running.stop().await?;
    Ok(())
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
/// path that it changes too.
#[inline(never)]
fn shared_path<'f>(change: Change, needs: &'f [&'f str]) -> LocalBoxFuture<'f, Result<Run>> {
    Box::pin(looked_at_shared_path(change, needs))
}

async fn looked_at_shared_path(change: Change, needs: &[&str]) -> Result<Run> {
    let files = ["src/a", "src/b", "src/c", "src/d"];
    let rig = super::super::super::repository::change("", None, &[files[0]]).await?;
    let set = set_up(rig, Work::Queued, 6).await?;
    Fleet::rows(
        set.0.dir.path(),
        "[github.gate.demo.units.repository]\nverdicts=['linux-x86_64']\n",
    )?;
    let (run, _) = split_asks(set, &files, "", 4, Some("src/shared")).await?;
    caught_up(&run).await?;
    one_by_one(&run)?;
    flow_needs(&run, needs).await?;
    {
        let mut round = Box::pin(run.lander.exercise_round("demo"));
        let last = "get:doc.forge.risk.demo.37";
        let looking = held_at(&run.hub, round.as_mut(), last, |_| true).await;
        changes(&run, change, 35).await?;
        looking.open();
        round.await?;
    }
    caught_up(&run).await?;
    Ok(run)
}

/// The next look finds the same group.
async fn dependants_leave(change: Change, needs: &[&str]) -> Result<()> {
    let run = shared_path(change, needs).await?;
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

/// It is over, so nothing waits for it, as in the next look.
#[tokio::test]
async fn a_closed_member_without_its_ref_keeps_out_no_other() -> Result<()> {
    let run = shared_path(Change::ClosedNoRef, &["tested", "no-hold"]).await?;
    let status = told(&run.hub, 35).pop().unwrap();
    assert!(row(&status, 1).1.contains("PR closed"), "{status:?}");
    for _ in 0..2 {
        let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
        let members = saved["train_gate"]["members"].as_array().unwrap();
        let prs: Vec<_> = members.iter().map(|m| &m["staged"]["pr"]).collect();
        assert_eq!(prs, [34, 36, 37]);
        assert!(saved["review_wait"]["excluded"]["land-36"].is_null());
        assert_eq!(requests(&run).len(), 1);
        run.lander.exercise_round("demo").await?;
    }
    run.running.stop().await?;
    Ok(())
}

/// The change of #34 comes while the look is at the document of `reading`, and the index stays
/// behind it. Gives the last status of #34.
async fn first_leaves(run: &Run, change: Change, reading: u64) -> Result<Message> {
    {
        let mut round = Box::pin(run.lander.exercise_round("demo"));
        let last = format!("get:doc.forge.risk.demo.{reading}");
        let looking = held_at(&run.hub, round.as_mut(), &last, |_| true).await;
        let intake = stop_intake(run).await?;
        changes(run, change, 34).await?;
        looking.open();
        round.await?;
        intake.open();
    }
    Ok(told(&run.hub, 34).pop().unwrap())
}

#[tokio::test]
async fn the_only_member_is_told_the_hold_that_left_no_group() -> Result<()> {
    let (run, _) = trial(1).await?;
    forge_list(&run, true)?;
    one_by_one(&run)?;
    let status = first_leaves(&run, Change::HoldToldOnly, 34).await?;
    assert!(requests(&run).is_empty());
    assert_eq!(row(&status, 7), ("fails", HELD));
    assert!(row(&status, 9).1.contains(HELD));
    run.running.stop().await?;
    Ok(())
}

/// The first is closed after the look, so the second is judged again, now on the published
/// `main`. Its tier is needed only to land.
#[tokio::test]
async fn a_member_judged_again_below_its_tier_is_still_told_the_minimum() -> Result<()> {
    let run = second_below_its_tier().await?;
    one_by_one(&run)?;
    flow_needs(&run, &["pull-request", "no-hold", "tested"]).await?;
    {
        let mut round = Box::pin(run.lander.exercise_round("demo"));
        let last = "get:doc.forge.risk.demo.35";
        let looking = held_at(&run.hub, round.as_mut(), last, |_| true).await;
        changes(&run, Change::Closed, 34).await?;
        looking.open();
        round.await?;
    }
    let batch = second_told_its_minimum(&run).await?;
    assert!(batch.starts_with("train member 1 of 1"), "{batch}");
    run.running.stop().await?;
    Ok(())
}

/// What came since can have changed the tier too, so none is told with the reason. No event
/// tells of the moved head.
#[tokio::test]
async fn a_member_that_leaves_is_told_no_minimum_from_before_the_change() -> Result<()> {
    for (change, last, item, why) in [
        (Change::HoldToldOnly, 34, 7, HELD),
        // The tier of the first is judged by then.
        (Change::Head, 35, 1, "the pull request head moved to"),
    ] {
        let (run, _) = trial(last as usize - 33).await?;
        one_by_one(&run)?;
        flow_needs(&run, &["pull-request", "no-hold", "tested"]).await?;
        run.fleet.adaptor.on_result(|doc| {
            doc["read"]["subjects"][1]["labels"]["names"] = json!(["risk:sensitive"]);
        });
        let head = run.fleet.on("refs/pull/34/head").await?;
        run.fleet.adaptor.refresh(34, &head, None).await?;
        let status = first_leaves(&run, change, last).await?;
        let left = "left out of the train that formed just now: ";
        let said = row(&status, 9).1;
        assert!(said.starts_with(left) && said.contains(why), "{status:?}");
        assert!(row(&status, item).1.contains(why), "{status:?}");
        assert!(status.body.get("minimum_tier").is_none(), "{status:?}");
        run.running.stop().await?;
    }
    Ok(())
}
