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

/// A merge of pull request 34 by the lander's address, on `main`.
async fn by_a_lander(fleet: &Fleet) -> Result<String> {
    let (ws, s) = (&fleet.rig.primary, &fleet.rig.staged);
    let who = CommitIdentity {
        name: "hgl-ai lander".into(),
        email: "lander@hgl-ai.invalid".into(),
    };
    let merge = ws
        .commit_tree(&s.tree, &[&s.main, &s.head], "own", &who, Time::UNIX_EPOCH)
        .await?;
    ws.run_checked(&["update-ref", MAIN, &merge], None, None)
        .await?;
    told(fleet, "pr-34", 34, &s.head, &merge).await?;
    Ok(merge)
}

/// EVT no longer holds the event of the lander's own landing. The mark that states
/// its attempt tells it from a merge of v2's lander, which has the same address.
#[tokio::test]
async fn a_landers_merge_without_its_event_is_told_apart_by_the_mark() -> Result<()> {
    for marked in [true, false] {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        let (ws, r) = (&fleet.rig.primary, &fleet.rig);
        if marked {
            let land = Land {
                pr: 34,
                base: r.staged.main.clone(),
                head: r.staged.head.clone(),
                visit: visit_of(&r.visit, 34),
                by: By::Rules,
                evidence: Some(Evidence {
                    issues: vec![],
                    facts: "f".repeat(64),
                    hub: vec![Bound {
                        stream: "EVT".into(),
                        subject: "evt.forge.pr".into(),
                        after: 1,
                        created: Time::UNIX_EPOCH,
                    }],
                    settings: "0".repeat(64),
                }),
            };
            let attempt = Attempt::new(&r.receiver, &hgl_ai_kit::hub::new_id(), Some(land));
            let mark = r.remote.mark(&r.mark, &attempt).await?;
            let args = ["cat-file", "commit", &mark];
            let text = r.remote.ws.run_checked(&args, None, None).await?;
            let args = ["hash-object", "-t", "commit", "-w", "--stdin"];
            ws.run_checked(&["mktree"], None, Some(b"")).await?;
            ws.run_checked(&args, None, Some(text.as_bytes())).await?;
            ws.run_checked(&["update-ref", MARK, &mark], None, None)
                .await?;
        }
        let own = by_a_lander(&fleet).await?;
        let head = with_text(ws, &own, "docs/b", "3\n").await?;
        let by_hand = merged(&fleet, &own, &head).await?;
        told(&fleet, "pr-35", 35, &head, &by_hand).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        until(&lander, &hub, |hub| passed(hub, &by_hand)).await;
        assert!(passed(&hub, &own));
        let expected: &[u64] = if marked { &[35] } else { &[34, 35] };
        assert_eq!(recorded(&hub), expected);
        running.stop().await?;
    }
    Ok(())
}

/// Two merges of the same unit, both recorded late: the later one names it, and no
/// record names an older `main` than the present one.
#[tokio::test]
async fn a_merge_recorded_late_brings_back_no_older_main_or_unit() -> Result<()> {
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
    let merges = [&first, &second];
    for (event, merge) in landed.iter().zip(merges) {
        assert_eq!(event.body["merge"]["merge_commit"], *merge);
        assert_eq!(event.body["merge"]["resulting_main"], second);
    }
    assert_eq!(landed[0].body["units"], json!([]));
    assert_eq!(landed[1].body["units"][0]["unit"], "demo");
    running.stop().await?;
    Ok(())
}

/// The refresh of the kit's dependencies changes the unit's lock, and its landing
/// names no unit. Another change after it must not hide that.
#[tokio::test]
async fn a_unit_whose_lock_alone_was_refreshed_since_is_named() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let (ws, base) = (&fleet.rig.primary, fleet.rig.staged.main.clone());
    let head = with_text(ws, &base, "units/demo/unit.toml", MANIFEST).await?;
    let first = merged(&fleet, &base, &head).await?;
    let locks = with_text(ws, &first, "kit/Cargo.lock", "1\n").await?;
    let locks = with_text(ws, &locks, "units/demo/Cargo.lock", "1\n").await?;
    let refreshed = merged(&fleet, &first, &locks).await?;
    let docs = with_text(ws, &refreshed, "docs/b", "3\n").await?;
    let last = merged(&fleet, &refreshed, &docs).await?;
    told(&fleet, "pr-34", 34, &head, &first).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| passed(hub, &first)).await;
    let body = stated(&hub, LANDED).remove(0).body;
    assert_eq!(body["units"][0]["unit"], "demo");
    assert_eq!(body["merge"]["resulting_main"], last);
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
