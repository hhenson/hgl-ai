//! A served repository on which a person merges by hand (hgl-ai#4328): each merge
//! is recorded once with the mark `owner`, and the lander's own landing is not
//! recorded again.
use super::follow::{MANIFEST, merged, recorded, told, unmoved};
use super::repository::with_text;
use super::*;

const BYHAND: &str = "doc.lander.byhand.demo";

/// The place after this merge is saved.
fn passed(hub: &MemoryHub, merge: &str) -> bool {
    let last = hub.writes().into_iter().rfind(|w| w.name == BYHAND);
    let mains = last.and_then(|w| w.value["mains"].as_array().cloned());
    mains.is_some_and(|mains| mains.iter().any(|main| main == merge))
}

#[tokio::test]
async fn a_merge_by_hand_is_recorded_once() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let (ws, base) = (&fleet.rig.primary, fleet.rig.staged.main.clone());
    let head = &fleet.rig.staged.head;
    let head = with_text(ws, head, "units/demo/unit.toml", MANIFEST).await?;
    let first = merged(&fleet, &base, &head).await?;
    // Before this lander first ran.
    told(&fleet, "pr-34", 34, &head, &first).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| passed(hub, &first)).await;
    let event = stated(&hub, LANDED).remove(0);
    assert_eq!(
        event.body,
        json!({
            "merge": {"merge_commit": first, "resulting_main": first, "previous_main": base},
            // As the owner's row of the unit has it.
            "units": [{"unit": "demo", "platforms": ["linux-x86_64"]}],
            "mark": "owner"
        })
    );
    let about = event.env.about.as_ref().unwrap();
    assert_eq!((about.pr, about.head.as_deref()), (Some(34), Some(&*head)));
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));

    // Forge tells of it again, and of the next one.
    told(&fleet, "pr-34-again", 34, &head, &first).await?;
    let head = with_text(ws, &first, "docs/b", "3\n").await?;
    let second = merged(&fleet, &first, &head).await?;
    told(&fleet, "pr-35", 35, &head, &second).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| passed(hub, &second)).await;
    assert_eq!(recorded(&hub), [34, 35]);
    unmoved(&fleet, &second).await?;
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn the_landers_own_landing_is_not_recorded_again() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, landed).await;
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));
    let own = fleet.on(MAIN).await?;
    told(&fleet, "pr-34", 34, &fleet.rig.staged.head, &own).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| passed(hub, &own)).await;
    let events = stated(&hub, LANDED);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].body["mark"], "rules");
    running.stop().await?;
    Ok(())
}

/// EVT no longer holds the event of the lander's own landing.
#[tokio::test]
async fn a_merge_that_the_lander_committed_is_not_the_owners() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let (ws, s) = (&fleet.rig.primary, fleet.rig.staged.clone());
    let who = CommitIdentity {
        name: "hgl-ai lander".into(),
        email: "lander@hgl-ai.invalid".into(),
    };
    let own = ws
        .commit_tree(&s.tree, &[&s.main, &s.head], "own", &who, Time::UNIX_EPOCH)
        .await?;
    ws.run_checked(&["update-ref", MAIN, &own], None, None)
        .await?;
    told(&fleet, "pr-34", 34, &s.head, &own).await?;
    let head = with_text(ws, &own, "docs/b", "3\n").await?;
    let by_hand = merged(&fleet, &own, &head).await?;
    told(&fleet, "pr-35", 35, &head, &by_hand).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| passed(hub, &by_hand)).await;
    assert!(passed(&hub, &own));
    assert_eq!(recorded(&hub), [35]);
    running.stop().await?;
    Ok(())
}

/// Two merges of the same unit: the older one must not bring its version back.
#[tokio::test]
async fn a_merge_recorded_late_names_no_unit_that_has_changed_since() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let (ws, base) = (&fleet.rig.primary, fleet.rig.staged.main.clone());
    let head = with_text(ws, &base, "units/demo/unit.toml", MANIFEST).await?;
    let first = merged(&fleet, &base, &head).await?;
    let next = with_text(ws, &first, "units/demo/c", "3\n").await?;
    let second = merged(&fleet, &first, &next).await?;
    told(&fleet, "pr-34", 34, &head, &first).await?;
    told(&fleet, "pr-35", 35, &next, &second).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| passed(hub, &second)).await;
    assert_eq!(recorded(&hub), [34, 35]);
    let landed = stated(&hub, LANDED);
    assert_eq!(landed[0].body["units"], json!([]));
    assert_eq!(landed[1].body["units"][0]["unit"], "demo");
    running.stop().await?;
    Ok(())
}

/// The place is not saved, the event is out and its place is not, or the event fails.
#[tokio::test]
async fn a_write_that_fails_records_the_merge_by_hand_once() -> Result<()> {
    for (point, after) in [(BYHAND, 0), (BYHAND, 1), (LANDED, 0)] {
        let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        let s = fleet.rig.staged.clone();
        let merge = merged(&fleet, &s.main, &s.head).await?;
        told(&fleet, "pr-34", 34, &s.head, &merge).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        hub.cut(point, after);
        retried(&fleet, &lander, &hub, &idle, |hub| passed(hub, &merge)).await;
        assert_eq!(recorded(&hub), [34], "{point} {after}");
        running.stop().await?;
    }
    Ok(())
}
