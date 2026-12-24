//! `override merge` (#4327): the head that it names lands without its evidence, by
//! the same receiver, and once.
use super::repository::{change, set_up, with_text};
use super::*;

const OVERRIDE: &str = "evt.lander.override";
const ROWS: &str = "[github.gate.demo.units.demo]\nverdicts=['linux-x86_64']\n\
                    [github.gate.demo.units.next]\nverdicts=['linux-x86_64','macos-arm64']\n";

fn merge_of(id: &str, head: &str) -> Draft {
    let item = json!({"repo":"demo","pr":34,"head":head});
    let body = json!({"way":"merge","item":item,"reason":"the gate\ncannot run"});
    Draft::new("req.lander.override", body).id(id)
}

/// A change of the unit `demo` with these files. No gate of it ends.
async fn changed(files: &[&str]) -> Result<(Fleet, MemoryHub)> {
    let rig = change("demo", Some("units/demo/unit.toml"), files).await?;
    set_up(rig, ROWS, Work::Silent).await
}

/// What Forge tells of the change: there is no turn, no review and no build.
async fn told(fleet: &Fleet) -> Result<()> {
    let mut facts = fleet.facts().await?;
    facts.retain(|m| m.env.sender == "forge");
    fleet.publish(&facts).await
}

/// Act while the landing loops run.
async fn beside<T>(lander: &Lander, act: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::select! {
        biased;
        done = act => done,
        ended = lander.work() => panic!("{ended:?}"),
    }
}

async fn point(fleet: &Fleet, name: &str, to: &str) -> Result<()> {
    let args = ["update-ref", name, to];
    fleet.rig.primary.run_checked(&args, None, None).await?;
    Ok(())
}

/// The names of the prerequisites that did not hold.
fn unmet(landed: &Message) -> Vec<&str> {
    let lines = landed.body["override"]["unmet"].as_array().unwrap();
    lines.iter().map(|l| l["name"].as_str().unwrap()).collect()
}

fn overrides(hub: &MemoryHub) -> Vec<Value> {
    let all = stated(hub, OVERRIDE);
    all.into_iter().map(|m| m.body).collect()
}

#[tokio::test]
async fn an_override_lands_a_head_without_a_gate_or_a_review() -> Result<()> {
    let (fleet, hub) = changed(&["units/demo/b"]).await?;
    told(&fleet).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let head = fleet.rig.staged.head.clone();
    let reply = beside(&lander, async {
        // It waits for its evidence, and the override does not wait for it.
        fleet.ask("coordinator", fleet.landing()).await?;
        hub.until(|hub| !stated(hub, STATUS).is_empty()).await;
        let reply = fleet.ask("operator", merge_of("over-1", &head)).await?;
        hub.until(landed).await;
        Ok::<_, anyhow::Error>(reply)
    })
    .await?;
    assert_eq!(reply.state, Said::Done, "{reply:?}");

    let all = stated(&hub, LANDED);
    assert_eq!(all.len(), 1);
    let (event, s) = (&all[0], &fleet.rig.staged);
    assert_eq!(event.body["mark"], "override");
    assert_eq!(event.body["merge"]["previous_main"], s.main);
    assert_eq!(event.body["merge"]["merge_commit"], fleet.on(MAIN).await?);
    let units = json!([{"unit":"demo","platforms":["linux-x86_64"]}]);
    assert_eq!(event.body["units"], units);
    let about = event.env.about.as_ref().unwrap();
    assert_eq!((about.pr, about.head.as_ref()), (Some(34), Some(&head)));
    let said = &event.body["override"];
    assert_eq!(
        (&said["request"], &said["by"]),
        (&json!("over-1"), &json!("operator"))
    );
    assert_eq!(said["reason"], "the gate cannot run");
    for name in ["receipt", "gate"] {
        assert!(unmet(event).contains(&name), "{said}");
    }

    // The receiver took it as an override, with no evidence.
    let pushed = attempts(&fleet.rig.primary);
    assert_eq!(pushed.len(), 1);
    let land = &pushed[0]["land"];
    assert_eq!(
        (&land["by"], &land["head"]),
        (&json!("override"), &json!(head))
    );
    assert!(land.get("evidence").is_none());

    let status = stated(&hub, STATUS);
    let status = status
        .iter()
        .find(|m| m.body["request"] == "over-1")
        .unwrap();
    assert_eq!(row(status, 2).0, "missing", "{}", status.body);
    assert_eq!(row(status, 5).0, "missing", "{}", status.body);
    let summary = status.body["summary"].as_str().unwrap();
    assert!(
        summary.contains("override over-1 by operator sets it aside"),
        "{summary}"
    );
    assert!(status.body.get("queue").is_none());

    // The ask for the same head is over, and no refusal says otherwise.
    assert_eq!(fleet.asks().await?, json!([]));
    assert!(stated(&hub, REFUSED).is_empty());
    let record = &overrides(&hub)[0];
    assert_eq!(record["outcome"], "done");
    let aside = record["set_aside"].as_array().unwrap();
    assert_eq!(aside.len(), unmet(event).len());
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn an_override_of_a_change_that_crosses_units_names_each() -> Result<()> {
    let (fleet, hub) = changed(&["units/demo/b", "units/next/unit.toml"]).await?;
    told(&fleet).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let request = merge_of("over-1", &fleet.rig.staged.head);
    let reply = beside(&lander, fleet.ask("operator", request)).await?;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    let event = stated(&hub, LANDED).remove(0);
    let units = json!([
        {"unit":"demo","platforms":["linux-x86_64"]},
        {"unit":"next","platforms":["linux-x86_64","macos-arm64"]}
    ]);
    assert_eq!(event.body["units"], units);
    let lines = event.body["override"]["unmet"].to_string();
    assert!(lines.contains("the change crosses units"), "{lines}");
    running.stop().await?;
    Ok(())
}

/// Nothing on the forge moves, and the same override is never tried again.
#[tokio::test]
async fn an_override_of_a_moved_head_or_a_conflict_is_refused_and_spent() -> Result<()> {
    const PULL: &str = "refs/pull/34/head";
    for (moves, why) in [
        (&[PULL, SOURCE][..], "the pull request head moved to"),
        (&[SOURCE], "the source branch moved to"),
        (&[MAIN], "the head conflicts with main"),
    ] {
        let (fleet, hub) = changed(&["units/demo/b"]).await?;
        told(&fleet).await?;
        let s = fleet.rig.staged.clone();
        let other = with_text(&fleet.rig.primary, &s.main, "units/demo/b", "other\n").await?;
        for name in moves {
            point(&fleet, name, &other).await?;
        }
        let main = fleet.on(MAIN).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        beside(&lander, async {
            let reply = fleet.ask("operator", merge_of("over-1", &s.head)).await?;
            assert_eq!(reply.state, Said::Refused, "{reply:?}");
            let reason = reply.reason.unwrap();
            assert!(reason.contains(why), "{reason}");
            assert_eq!(fleet.on(MAIN).await?, main);
            assert_eq!(fleet.on(MARK).await?, fleet.rig.mark);

            // The cause has gone, and the answer stands.
            for (name, to) in [(PULL, &s.head), (SOURCE, &s.head), (MAIN, &s.main)] {
                point(&fleet, name, to).await?;
            }
            let again = fleet.ask("operator", merge_of("over-1", &s.head)).await?;
            assert_eq!((again.state, again.repeated), (Said::Refused, true));
            Ok::<_, anyhow::Error>(())
        })
        .await?;
        assert_eq!(fleet.on(MAIN).await?, s.main);
        assert_eq!(fleet.on(MARK).await?, fleet.rig.mark);
        assert!(attempts(&fleet.rig.primary).is_empty());
        assert!(stated(&hub, LANDED).is_empty());
        assert_eq!(overrides(&hub).len(), 1);
        running.stop().await?;
    }
    Ok(())
}

/// The lander stops with the attempt saved: before its push, or after it with the
/// answer lost. The next one settles it from Git and answers once.
#[tokio::test]
async fn an_override_is_settled_once_after_a_restart() -> Result<()> {
    for pushed in [false, true] {
        let (fleet, hub) = changed(&["units/demo/b"]).await?;
        told(&fleet).await?;
        let s = fleet.rig.staged.clone();
        let (lander, running) = fleet.start(fleet.site()).await?;
        let stop = async {
            hub.until(saved).await;
            if pushed {
                loop {
                    // The first lease refresh after the push.
                    let refresh = hub.gate(&format!("put:{KEY}"));
                    refresh.reached().await;
                    if fleet.on(MAIN).await? != s.main {
                        break;
                    }
                    refresh.open();
                }
            }
            Ok::<_, anyhow::Error>(())
        };
        beside(&lander, async {
            tokio::select! {
                biased;
                done = stop => done,
                reply = fleet.ask("operator", merge_of("over-1", &s.head)) => {
                    panic!("answered before the stop: {reply:?}")
                }
            }
        })
        .await?;
        running.stop().await?;
        drop(lander);
        let main = fleet.on(MAIN).await?;
        assert_eq!(main != s.main, pushed);
        assert!(stated(&hub, LANDED).is_empty() && overrides(&hub).is_empty());

        fleet.clock.advance(seconds(600));
        let (lander, running) = fleet.start(fleet.site()).await?;
        until(&lander, &hub, |hub| !stated(hub, OVERRIDE).is_empty()).await;
        // No second push: its sender waits no more.
        assert_eq!(fleet.on(MAIN).await?, main);
        assert_eq!(attempts(&fleet.rig.primary).len(), usize::from(pushed));
        assert_eq!(stated(&hub, LANDED).len(), usize::from(pushed));
        let outcome = if pushed { "done" } else { "refused" };
        assert_eq!(overrides(&hub)[0]["outcome"], outcome);

        // Asked again it says the same, and a new one lands what did not land.
        beside(&lander, async {
            let again = fleet.ask("operator", merge_of("over-1", &s.head)).await?;
            assert!(again.repeated, "{again:?}");
            assert_eq!(again.state == Said::Done, pushed);
            let next = fleet.ask("operator", merge_of("over-2", &s.head)).await?;
            assert_eq!(next.state == Said::Done, !pushed, "{next:?}");
            Ok::<_, anyhow::Error>(())
        })
        .await?;
        assert_eq!(stated(&hub, LANDED).len(), 1);
        assert_eq!(attempts(&fleet.rig.primary).len(), 1);
        running.stop().await?;
    }
    Ok(())
}
