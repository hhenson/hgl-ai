//! The gates of several asks at once, and one that counts on a later `main`
//! (hgl-ai#4751), from real Git against played peers.
use super::matrix::{install_checks, rig};
use super::repository::{set_up, with_text};
use super::*;

/// The review asks for the current main, which each landing moves. It is not the
/// matter here, so the settings waive it.
fn units() -> String {
    let row = |unit| format!("[github.gate.demo.units.{unit}]\nverdicts=['linux-x86_64']\n");
    let rows = ["builder", "demo", "next"].map(row).concat();
    format!("tiers.2.review_receipt=false\n{rows}")
}

/// Three pull requests from 34 on that write these files, each asked for, and the
/// lander with this figure.
async fn asked(
    work: Work,
    files: [&str; 3],
    gates: u32,
) -> Result<(Fleet, MemoryHub, Arc<Lander>, Running)> {
    let (fleet, hub) = set_up(rig(&files[..1]).await?, &units(), work).await?;
    install_checks(&fleet)?;
    fleet.figures(&format!("gates_ahead={gates}"))?;
    let s = &fleet.rig.staged;
    let ws = &fleet.rig.primary;
    // As the lander saves it when it first sees the head.
    let own = fleet.hub("lander");
    let mut seen = own.doc_get(VISITS).await?.unwrap();
    let mut row = seen.value["seen"]["34"].clone();
    row["visit"] = json!(visit_of(&fleet.rig.visit, 36));
    seen.value["seen"]["36"] = row;
    own.doc_update(VISITS, seen.value, seen.revision).await?;
    let facts = fleet.facts().await?;
    fleet.publish(&facts).await?;
    let mut asks = vec![fleet.landing()];
    for (n, file) in (1..).zip(&files[1..]) {
        let pr = 34 + n;
        let head = with_text(ws, &s.main, file, "2\n").await?;
        let name = format!("refs/pull/{pr}/head");
        ws.run_checked(&["update-ref", &name, &head], None, None)
            .await?;
        fleet.publish(&for_other(&facts, &s.head, &head, n)).await?;
        let mut ask = fleet.landing_of(&format!("land-{pr}"), pr, &head);
        ask.about.as_mut().unwrap().issue = Some(12 + n);
        asks.push(ask);
    }
    let (lander, running) = fleet.start(fleet.site()).await?;
    for ask in asks {
        let reply = fleet.ask("coordinator", ask).await?;
        assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    }
    Ok((fleet, hub, lander, running))
}

const THREE: [&str; 3] = [
    "units/demo/src/a",
    "units/next/src/a",
    "units/builder/src/a",
];

/// The pull request and the main of each gate, in the order asked for.
fn gates(hub: &MemoryHub) -> Vec<(u64, String)> {
    let of = |m: &Message| {
        let base = m.body["base"].as_str().unwrap().to_owned();
        (m.body["issue"].as_u64().unwrap(), base)
    };
    stated(hub, GATE).iter().map(of).collect()
}

fn landings(hub: &MemoryHub) -> Vec<u64> {
    let events = stated(hub, LANDED);
    let pr = |m: &Message| m.env.about.as_ref().unwrap().pr.unwrap();
    events.iter().map(pr).collect()
}

/// In the order of the queue: one whose results come first can land first.
fn sorted(mut all: Vec<u64>) -> Vec<u64> {
    all.sort_unstable();
    all
}

fn told(hub: &MemoryHub, pr: u64) -> Vec<Message> {
    let mut all = stated(hub, STATUS);
    all.retain(|m| m.body["pr"] == pr);
    all
}

/// No gate has an answer before the third is asked for.
#[tokio::test]
async fn three_asks_of_three_units_land_with_gates_that_overlap() -> Result<()> {
    let (fleet, hub, lander, running) = asked(Work::Together(3), THREE, 6).await?;
    until(&lander, &hub, |hub| {
        landed(hub) || !stated(hub, REFUSED).is_empty()
    })
    .await;
    assert!(stated(&hub, REFUSED).is_empty());
    assert_eq!(sorted(landings(&hub)), [34, 35, 36]);
    // One for each, on the main from before the first landing.
    let first = &fleet.rig.staged.main;
    assert_eq!(gates(&hub), [34, 35, 36].map(|pr| (pr, first.clone())));
    // Each landed on the merge with the main of that moment.
    let merges = stated(&hub, LANDED);
    let mut main = first.clone();
    for landed in &merges {
        assert_eq!(landed.body["merge"]["previous_main"], json!(main));
        main = landed.body["merge"]["merge_commit"]
            .as_str()
            .unwrap()
            .into();
    }
    assert_eq!(fleet.on(MAIN).await?, main);
    // The status and the record name the main of the gate.
    let last = landings(&hub)[2];
    let ready = told(&hub, last).pop().unwrap();
    let said = format!("passed on main {}", &first[..12]);
    assert!(row(&ready, 5).1.contains(&said), "{}", ready.body);
    let saved = fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    assert_eq!(saved["attempt"]["proofs"][0]["main"], json!(first));
    running.stop().await?;
    Ok(())
}

/// `main` moves while the first gate is under way.
#[tokio::test]
async fn a_landing_in_the_kit_asks_for_the_gate_again_and_one_in_another_unit_does_not()
-> Result<()> {
    for (moved, again) in [
        ("kit/src/lib.rs", true),
        ("contracts/b.json", true),
        ("docs/a", true),
        ("units/checks/src/a", true),
        ("units/demo/src/b", true),
        ("units/next/src/b", false),
    ] {
        let work = Work::Slow("demo");
        let (fleet, hub) = set_up(rig(&THREE[..1]).await?, &units(), work).await?;
        install_checks(&fleet)?;
        let (lander, running) = super::repository::begin(&fleet).await?;
        let taken = |hub: &MemoryHub| {
            let mut writes = hub.writes().into_iter();
            writes.any(|w| w.name.starts_with("doc.builder.build."))
        };
        until(&lander, &hub, taken).await;
        let ws = &fleet.rig.primary;
        let first = fleet.rig.staged.main.clone();
        let main = with_text(ws, &first, moved, "3\n").await?;
        ws.run_checked(&["update-ref", MAIN, &main], None, None)
            .await?;
        // The loops start again, as after a restart: the builder's record tells of the gate.
        let asked = |m: &Message| m.body["main"] == json!(main) && row(m, 5).1.contains(" asked");
        until(&lander, &hub, |hub| told(hub, 34).iter().any(asked)).await;
        let mut on = vec![(34, first)];
        if again {
            on.push((34, main.clone()));
        }
        assert_eq!(gates(&hub), on, "{moved}");
        assert!(landings(&hub).is_empty());
        running.stop().await?;
    }
    Ok(())
}

/// Two have landed, and the third gate is still under way when the lander stops.
#[tokio::test]
async fn a_restart_between_the_gates_repeats_none() -> Result<()> {
    let (fleet, hub, lander, running) = asked(Work::Slow("builder"), THREE, 6).await?;
    until(&lander, &hub, |hub| landings(hub).len() == 2).await;
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));
    let main = fleet.on(MAIN).await?;
    let before = told(&hub, 36).len();
    let (lander, running) = fleet.start(fleet.site()).await?;
    let asked = |m: &Message| m.body["main"] == json!(main) && row(m, 5).1.contains(" asked");
    until(&lander, &hub, |hub| {
        told(hub, 36)[before..].iter().any(asked)
    })
    .await;
    let first = &fleet.rig.staged.main;
    assert_eq!(gates(&hub), [34, 35, 36].map(|pr| (pr, first.clone())));
    assert_eq!(sorted(landings(&hub)), [34, 35]);
    running.stop().await?;
    Ok(())
}

/// With 1 only the first in line has a gate. The figure is read on the running service.
#[tokio::test]
async fn the_figure_says_how_many_gates_there_are_at_once() -> Result<()> {
    let (fleet, hub, lander, running) = asked(Work::Silent, THREE, 1).await?;
    let all_told = |hub: &MemoryHub| (34..=36).all(|pr| !told(hub, pr).is_empty());
    until(&lander, &hub, all_told).await;
    let of = |hub: &MemoryHub| gates(hub).into_iter().map(|g| g.0).collect::<Vec<_>>();
    assert_eq!(of(&hub), [34]);
    fleet.figures("gates_ahead=2")?;
    until(&lander, &hub, |hub| gates(hub).len() > 1).await;
    assert_eq!(of(&hub), [34, 35]);
    fleet.figures("gates_ahead=6")?;
    until(&lander, &hub, |hub| gates(hub).len() > 2).await;
    assert_eq!(of(&hub), [34, 35, 36]);
    running.stop().await?;
    Ok(())
}

/// The landing of the first would void a gate of the second, so that waits. It holds up
/// no gate of another unit.
#[tokio::test]
async fn a_second_ask_of_one_unit_waits_for_the_first() -> Result<()> {
    let files = ["units/demo/src/a", "units/demo/src/b", "units/next/src/a"];
    let (_fleet, hub, lander, running) = asked(Work::Silent, files, 6).await?;
    until(&lander, &hub, |hub| gates(hub).len() > 1).await;
    let of: Vec<_> = gates(&hub).into_iter().map(|g| g.0).collect();
    assert_eq!(of, [34, 36]);
    running.stop().await?;
    Ok(())
}
