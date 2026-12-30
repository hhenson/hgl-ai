//! A served repository on which a person merges by hand (hgl-ai#4328): each merge
//! is recorded once with the mark `owner`, and the lander's own landing is not
//! recorded again.
use super::follow::{MANIFEST, merged, moved, recorded, told, unmoved};
use super::renew::{left_open, renew};
use super::repository::with_text;
use super::*;

const BYHAND: &str = "doc.lander.byhand.demo";

/// The place after this merge is saved.
pub(super) fn passed(hub: &MemoryHub, merge: &str) -> bool {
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

/// A merge of this head onto `base` by the lander's address, on `main`.
async fn by_a_lander(fleet: &Fleet, base: &str, head: &str) -> Result<String> {
    let ws = &fleet.rig.primary;
    let who = CommitIdentity {
        name: "hgl-ai lander".into(),
        email: "lander@hgl-ai.invalid".into(),
    };
    let tree = ws.tree_of(head).await?;
    let merge = ws
        .commit_tree(&tree, &[base, head], "own", &who, Time::UNIX_EPOCH)
        .await?;
    moved(fleet, &merge).await?;
    Ok(merge)
}

/// The mark on the forge of this lander's attempt to land this head of pull request 34.
async fn attempted(fleet: &Fleet, base: &str, head: &str, by: By) -> Result<()> {
    let (ws, r) = (&fleet.rig.primary, &fleet.rig);
    let land = Land {
        repo: None,
        issue: None,
        pr: 34,
        base: base.into(),
        head: head.into(),
        visit: visit_of(&r.visit, 34),
        by,
        evidence: (by == By::Rules).then(|| Evidence {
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
    Ok(())
}

/// EVT no longer holds the event of the lander's own landing. The mark that states
/// its attempt tells it from a merge of v2's lander, which has the same address. A head
/// that came with it is recorded all the same, of an override as by hand (hgl-ai#4384).
#[tokio::test]
async fn a_landers_merge_without_its_event_is_told_apart_by_the_mark() -> Result<()> {
    for marked in [Some(By::Rules), Some(By::Override), None] {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        let (ws, r) = (&fleet.rig.primary, &fleet.rig);
        let inner = with_text(ws, &r.staged.main, "docs/inner", "1\n").await?;
        let outer = with_text(ws, &inner, "docs/outer", "2\n").await?;
        if let Some(by) = marked {
            attempted(&fleet, &r.staged.main, &outer, by).await?;
        }
        let own = by_a_lander(&fleet, &r.staged.main, &outer).await?;
        told(&fleet, "pr-34", 34, &outer, &own).await?;
        if marked.is_some() {
            // Its head came with the landing of 34, which only the mark tells of.
            told(&fleet, "pr-36", 36, &inner, &own).await?;
        }
        let head = with_text(ws, &own, "docs/b", "3\n").await?;
        let by_hand = merged(&fleet, &own, &head).await?;
        told(&fleet, "pr-35", 35, &head, &by_hand).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        until(&lander, &hub, |hub| passed(hub, &by_hand)).await;
        assert!(passed(&hub, &own));
        let expected: &[u64] = match marked {
            Some(_) => &[36, 35],
            None => &[34, 35],
        };
        assert_eq!(recorded(&hub), expected);
        if let Some(by) = marked {
            let body = stated(&hub, LANDED).remove(0).body;
            let mark = match by {
                By::Rules => "rules",
                By::Override => "owner",
            };
            assert_eq!((&body["mark"], &body["units"]), (&json!(mark), &json!([])));
        }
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

/// hgl-ai#4683: this lander's landing puts a unit back as an older merge had it. Forge tells
/// late of that older one, so the next fast-forward by hand is compared with it, and its
/// steps are over the lander's own. Forge tells of the own one before that, or last. Where
/// the mark on the forge is lost, the event alone shows it.
#[tokio::test]
async fn a_unit_that_the_landers_own_landing_named_is_not_named_again() -> Result<()> {
    use sha2::{Digest, Sha256};
    let rules =
        include_str!("../../../../contracts/lander/evt.lander.landed.v1.examples/ok/by-rules.json");
    let forced = include_str!(
        "../../../../contracts/lander/evt.lander.landed.v1.examples/ok/by-override.json"
    );
    for (by, example, marked, own_last) in [
        (By::Rules, rules, true, false),
        (By::Rules, rules, true, true),
        (By::Rules, rules, false, false),
        (By::Override, forced, true, false),
        (By::Override, forced, true, true),
        (By::Override, forced, false, false),
    ] {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        let (ws, base) = (&fleet.rig.primary, fleet.rig.staged.main.clone());
        let old_head = with_text(ws, &base, "units/demo/unit.toml", MANIFEST).await?;
        let old_head = with_text(ws, &old_head, "units/demo/c", "1\n").await?;
        let old = merged(&fleet, &base, &old_head).await?;
        let head = with_text(ws, &old, "units/demo/c", "2\n").await?;
        let changed = merged(&fleet, &old, &head).await?;
        let back = with_text(ws, &changed, "units/demo/c", "1\n").await?;
        if marked {
            attempted(&fleet, &changed, &back, by).await?;
        }
        let own = by_a_lander(&fleet, &changed, &back).await?;
        let next = with_text(ws, &own, "docs/c", "3\n").await?;
        moved(&fleet, &next).await?;

        let example: Value = serde_json::from_str(example)?;
        let mut body = example["body"].clone();
        body["merge"] =
            json!({"merge_commit": own, "resulting_main": own, "previous_main": changed});
        body["units"] = json!([{"unit": "demo", "platforms": ["linux-x86_64"]}]);
        let digest = format!("{:x}", Sha256::digest(format!("demo\0{}\0{own}", 34)));
        let landing = Draft::new(LANDED, body)
            .id(format!("merged-{}", &digest[..24]))
            .about(About {
                repo: Some("demo".into()),
                pr: Some(34),
                head: Some(back.clone()),
                ..Default::default()
            });
        fleet.hub("lander").publish(landing).await?;

        told(&fleet, "pr-41", 41, &head, &changed).await?;
        if !own_last {
            told(&fleet, "pr-34", 34, &back, &own).await?;
        }
        told(&fleet, "pr-40", 40, &old_head, &old).await?;
        told(&fleet, "pr-42", 42, &next, &next).await?;
        if own_last {
            told(&fleet, "pr-34", 34, &back, &own).await?;
        }
        let (lander, running) = fleet.start(fleet.site()).await?;
        until(&lander, &hub, |hub| passed(hub, &next) && passed(hub, &own)).await;
        assert_eq!(recorded(&hub), [34, 41, 40, 42]);
        // The first is the lander's own.
        for event in &stated(&hub, LANDED)[1..] {
            let case = (by, marked, own_last, &event.env.about);
            assert_eq!(event.body["units"], json!([]), "{case:?}");
        }
        running.stop().await?;
    }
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

/// The head of pull request 36 came onto `main` inside the lander's landing of 34: it
/// landed as that one did, and names no unit again (hgl-ai#4366). Others that Forge names
/// the same merge for did not come with it: a person marked them (hgl-ai#4384).
#[tokio::test]
async fn a_head_that_came_with_another_landing_is_recorded_as_that_one() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, landed).await;
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));
    let own = fleet.on(MAIN).await?;
    let (head, base) = (&fleet.rig.staged.head, &fleet.rig.staged.main);
    let unknown = "e".repeat(40);
    // The second was on `main` before the landing.
    let others = [
        (36, head, "rules"),
        (40, base, "owner"),
        (41, &unknown, "owner"),
    ];
    for (pr, head, _) in others {
        told(&fleet, &format!("pr-{pr}"), pr, head, &own).await?;
    }
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| recorded(hub).len() > 3).await;
    assert_eq!(recorded(&hub), [34, 36, 40, 41]);
    let events = stated(&hub, LANDED);
    for (event, (pr, head, mark)) in events[1..].iter().zip(others) {
        assert_eq!(event.env.about.as_ref().unwrap().head.as_ref(), Some(head));
        assert_eq!(
            event.body,
            json!({
                "merge": {"merge_commit": own, "resulting_main": own, "previous_main": base},
                "units": [],
                "mark": mark
            }),
            "{pr}"
        );
    }
    running.stop().await?;
    Ok(())
}

/// hgl-ai#4384: two pull requests of a stack came with one merge by hand. Forge can tell
/// of either first, and only that record names the units.
#[tokio::test]
async fn a_stack_merged_by_hand_names_its_units_once() -> Result<()> {
    for inner_first in [true, false] {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        let (ws, base) = (&fleet.rig.primary, fleet.rig.staged.main.clone());
        let inner = with_text(ws, &base, "units/demo/unit.toml", MANIFEST).await?;
        let outer = with_text(ws, &inner, "units/demo/c", "3\n").await?;
        let merge = merged(&fleet, &base, &outer).await?;
        let mut stack = [(35, &inner), (36, &outer)];
        if !inner_first {
            stack.reverse();
        }
        for (pr, head) in stack {
            told(&fleet, &format!("pr-{pr}"), pr, head, &merge).await?;
        }
        let (lander, running) = fleet.start(fleet.site()).await?;
        until(&lander, &hub, |hub| recorded(hub).len() > 1).await;
        assert_eq!(recorded(&hub), stack.map(|(pr, _)| pr));
        let landed = stated(&hub, LANDED);
        assert_eq!(landed[0].body["units"][0]["unit"], "demo");
        assert_eq!(landed[1].body["units"], json!([]));
        for event in landed {
            assert_eq!(event.body["mark"], "owner");
            assert_eq!(event.body["merge"]["merge_commit"], merge);
        }
        running.stop().await?;
    }
    Ok(())
}

const ASTRAY: &str = "the merge of #36 is not on main";

/// Forge tells of a merge of pull request 36 that `main` does not hold.
async fn astray(fleet: &Fleet) -> Result<()> {
    told(fleet, "pr-36", 36, &"e".repeat(40), &"d".repeat(40)).await
}

/// hgl-ai#4366: a trouble that has ended is not shown while there is more to read.
#[tokio::test]
async fn a_trouble_that_ended_is_not_shown_during_the_first_look() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    let (ws, s) = (&fleet.rig.primary, fleet.rig.staged.clone());
    let first = merged(&fleet, &s.main, &s.head).await?;
    let next = with_text(ws, &first, "docs/b", "3\n").await?;
    let second = merged(&fleet, &first, &next).await?;
    told(&fleet, "pr-34", 34, &s.head, &first).await?;
    told(&fleet, "pr-35", 35, &next, &second).await?;
    // Forge told of them before git showed them.
    let args = ["update-ref", MAIN, &s.main];
    ws.run_checked(&args, None, None).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let act = async {
        idle.notified().await;
        let shown = health(&fleet).await?;
        assert!(shown.contains("the merge of #34 is not on main"), "{shown}");
        let args = ["update-ref", MAIN, &second];
        ws.run_checked(&args, None, None).await?;
        // The place after 34, and after 35.
        let gates = [(); 2].map(|()| hub.gate(&format!("put:{BYHAND}")));
        gates[0].open();
        fleet.clock.advance(seconds(RETRY));
        gates[1].reached().await;
        let shown = health(&fleet).await?;
        assert!(shown.contains("no landing deferred by an error"), "{shown}");
        gates[1].open();
        hub.until(|hub| passed(hub, &second)).await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert_eq!(recorded(&hub), [34, 35]);
    running.stop().await?;
    Ok(())
}

/// hgl-ai#4366: a person can land by hand because a push is not settled.
#[tokio::test]
async fn a_merge_that_waits_shows_beside_a_push_that_is_not_settled() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    left_open(&fleet, &hub, false).await?;
    renew(&fleet)?;
    astray(&fleet).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let act = async {
        loop {
            // The first can be from before the restart.
            idle.notified().await;
            let shown = health(&fleet).await?;
            if shown.contains(ASTRAY) {
                assert!(shown.contains("not bound to this primary"), "{shown}");
                return Ok::<_, anyhow::Error>(());
            }
        }
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    running.stop().await?;
    Ok(())
}

/// hgl-ai#4366: a merge that waits does not hide why an ask does.
#[tokio::test]
async fn the_trouble_of_an_ask_shows_beside_a_merge_that_waits() -> Result<()> {
    let (fleet, _hub, idle) = Fleet::watched(Work::Once("hub unreachable at x: y")).await?;
    fleet.publish(&fleet.facts().await?).await?;
    astray(&fleet).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let act = async {
        loop {
            // The first can be from a look before the gate was asked for.
            idle.notified().await;
            let shown = health(&fleet).await?;
            assert!(shown.contains(ASTRAY), "{shown}");
            if shown.contains("did not take the gate request") {
                return Ok::<_, anyhow::Error>(());
            }
        }
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    running.stop().await?;
    Ok(())
}
