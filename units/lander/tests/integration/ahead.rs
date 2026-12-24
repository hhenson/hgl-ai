//! The gates of several asks at once, and one that counts on a later `main`
//! (hgl-ai#4751), from real Git against played peers.
use super::matrix::{rig, rig_with};
use super::repository::with_text;
use super::*;

/// The review asks for the current main, which each landing moves. It is not the
/// matter here, so the settings waive it.
fn units() -> String {
    let row = |unit| format!("[github.gate.demo.units.{unit}]\nverdicts=['linux-x86_64']\n");
    let rows = ["builder", "demo", "install", "next"].map(row).concat();
    format!("tiers.2.review_receipt=false\n{rows}")
}

/// A lander whose every wait between two looks is over at once.
struct Run {
    fleet: Fleet,
    hub: MemoryHub,
    idle: Arc<tokio::sync::Notify>,
    lander: Arc<Lander>,
    running: Running,
}

/// More waits than any of these tests has. None of them ends without this bound.
const WAITS: usize = 50;

impl Run {
    /// Run the landing loops until `done`, then drop them as a crash would.
    async fn until(&self, done: impl Fn(&MemoryHub) -> bool) -> Result<()> {
        let act = async {
            for _ in 0..WAITS {
                tokio::select! {
                    biased;
                    () = self.hub.until(&done) => return Ok::<_, anyhow::Error>(()),
                    () = self.idle.notified() => self.fleet.clock.advance(seconds(RETRY)),
                }
            }
            let last = stated(&self.hub, STATUS).pop().map(|m| m.body);
            let health = health(&self.fleet).await?;
            anyhow::bail!("not done: {health}, the last status is {last:?}")
        };
        tokio::select! {
            biased;
            done = act => done,
            ended = self.lander.work() => panic!("{ended:?}"),
        }
    }

    /// `done`, or an ask that was refused.
    async fn until_or_refused(&self, done: impl Fn(&MemoryHub) -> bool) -> Result<()> {
        self.until(|hub| done(hub) || !stated(hub, REFUSED).is_empty())
            .await
    }

    async fn restarted(self) -> Result<Self> {
        self.running.stop().await?;
        drop(self.lander);
        self.fleet.clock.advance(seconds(600));
        let (lander, running) = self.fleet.start(self.fleet.site()).await?;
        Ok(Self {
            lander,
            running,
            fleet: self.fleet,
            hub: self.hub,
            idle: self.idle,
        })
    }
}

/// The figure, where the waits after an error and after a quiet look are the same.
fn figure(fleet: &Fleet, gates: u32) -> Result<()> {
    let lease = 3 * RETRY;
    fleet.figures(&format!(
        "retry_seconds={RETRY}\nlease_seconds={lease}\ngates_ahead={gates}"
    ))
}

async fn set_up(
    rig: Rig,
    work: Work,
    gates: u32,
) -> Result<(Fleet, MemoryHub, Arc<tokio::sync::Notify>)> {
    let clock = ScriptedClock::at_epoch();
    let idle = Arc::new(tokio::sync::Notify::new());
    let hub = memory(Watched(clock.clone(), seconds(RETRY), idle.clone()));
    let of = hub.clone();
    let connect: Connect = Box::new(move |who| Arc::new(of.connect(who)));
    let fleet = Fleet::of(connect, clock, work, rig, &units()).await?;
    figure(&fleet, gates)?;
    Ok((fleet, hub, idle))
}

/// Three pull requests from 34 on that write these files, each asked for, and the
/// lander with this figure.
async fn asked(work: Work, files: [&str; 3], gates: u32) -> Result<Run> {
    let (fleet, hub, idle) = set_up(rig(&files[..1]).await?, work, gates).await?;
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
    Ok(Run {
        fleet,
        hub,
        idle,
        lander,
        running,
    })
}

const THREE: [&str; 3] = [
    "units/demo/src/a",
    "units/next/src/a",
    "units/builder/src/a",
];

/// The pull request and the main of each gate, in the order asked for. A request that
/// is sent again under its own ID is the same gate.
fn gates(hub: &MemoryHub) -> Vec<(u64, String)> {
    let mut all = stated(hub, GATE);
    let mut seen = std::collections::BTreeSet::new();
    all.retain(|m| seen.insert(m.env.id.clone()));
    let of = |m: &Message| {
        let base = m.body["base"].as_str().unwrap().to_owned();
        (m.body["issue"].as_u64().unwrap(), base)
    };
    all.iter().map(of).collect()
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
    let run = asked(Work::Together(3), THREE, 6).await?;
    run.until_or_refused(landed).await?;
    let (fleet, hub) = (&run.fleet, &run.hub);
    assert!(stated(hub, REFUSED).is_empty());
    assert_eq!(sorted(landings(hub)), [34, 35, 36]);
    // One for each, on the main from before the first landing.
    let first = &fleet.rig.staged.main;
    assert_eq!(gates(hub), [34, 35, 36].map(|pr| (pr, first.clone())));
    // Each landed on the merge with the main of that moment.
    let merges = stated(hub, LANDED);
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
    let last = landings(hub)[2];
    let ready = told(hub, last).pop().unwrap();
    let said = format!("passed on main {}", &first[..12]);
    assert!(row(&ready, 5).1.contains(&said), "{}", ready.body);
    let saved = fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    assert_eq!(saved["attempt"]["proofs"][0]["main"], json!(first));
    assert!(saved["gates"].is_null(), "{saved}");
    run.running.stop().await?;
    Ok(())
}

/// `main` gets this path while the one gate, of this unit, is under way, and the loops
/// stop. Gives `main` before and after.
async fn moved(unit: &'static str, path: &str) -> Result<(Run, [String; 2])> {
    let manifest = "name='install'\nplatforms=['linux-x86_64']\n";
    let more = [
        ("units/install/unit.toml", manifest),
        ("units/install/recipe.toml", TESTS),
        ("units/install/tests.toml", TESTS),
        ("units/rules/unit.toml", "name='rules'\n"),
    ];
    let file = format!("units/{unit}/src/a");
    let rig = rig_with(&more, &[(file.as_str(), "2\n")]).await?;
    let (fleet, hub, idle) = set_up(rig, Work::Slow(unit), 6).await?;
    let (lander, running) = super::repository::begin(&fleet).await?;
    let taken = |hub: &MemoryHub| {
        let mut writes = hub.writes().into_iter();
        writes.any(|w| w.name.starts_with("doc.builder.build."))
    };
    let run = Run {
        fleet,
        hub,
        idle,
        lander,
        running,
    };
    run.until(taken).await?;
    let ws = &run.fleet.rig.primary;
    let first = run.fleet.rig.staged.main.clone();
    let main = with_text(ws, &first, path, "3\n").await?;
    ws.run_checked(&["update-ref", MAIN, &main], None, None)
        .await?;
    Ok((run, [first, main]))
}

/// The builder and the tester end the first gate of this unit.
async fn finish(run: &Run, unit: &str, work: Work) -> Result<()> {
    let fleet = &run.fleet;
    let mut gates = stated(&run.hub, GATE).into_iter();
    let m = gates.find(|m| m.body["unit"] == unit).unwrap();
    let [id, base, head] = ["id", "base", "head"].map(|k| m.body[k].as_str().unwrap());
    let tree = fleet.rig.primary.merge_tree(base, head).await?.unwrap();
    let (builder, tester) = (fleet.hub("builder"), fleet.hub("tester"));
    answer_gate(builder.as_ref(), tester.as_ref(), work, &m, id, &tree).await
}

/// Line 5 says that the gate of this pull request is under way, on this `main`.
fn under_way(hub: &MemoryHub, pr: u64, main: &str) -> bool {
    let asked = |m: &Message| m.body["main"] == json!(main) && row(m, 5).1.contains(" asked");
    told(hub, pr).iter().any(asked)
}

#[tokio::test]
async fn a_gate_is_asked_for_again_once_one_of_its_inputs_can_differ() -> Result<()> {
    for (unit, path, again) in [
        ("demo", "kit/src/lib.rs", true),
        ("demo", "contracts/b.json", true),
        ("demo", "Cargo.lock", true),
        ("demo", "units/checks/src/a", true),
        ("demo", "units/demo/src/b", true),
        ("install", "units/rules/unit.toml", true),
        ("demo", "units/rules/unit.toml", false),
        ("demo", "units/next/src/b", false),
        ("demo", "docs/a", false),
        ("demo", "design/v3/a.md", false),
    ] {
        let (run, [first, main]) = moved(unit, path).await?;
        run.until(|hub| under_way(hub, 34, &main)).await?;
        let mut on = vec![(34, first)];
        if again {
            on.push((34, main));
        }
        assert_eq!(gates(&run.hub), on, "{unit} {path}");
        assert!(landings(&run.hub).is_empty());
        run.running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_gate_ends_the_ask_only_while_its_main_counts() -> Result<()> {
    for (path, counts) in [("units/next/src/b", true), ("units/checks/src/a", false)] {
        let (run, [first, main]) = moved("demo", path).await?;
        finish(&run, "demo", Work::BuildFails).await?;
        run.until_or_refused(|hub| !counts && under_way(hub, 34, &main))
            .await?;
        assert_eq!(
            stated(&run.hub, REFUSED).len(),
            usize::from(counts),
            "{path}"
        );
        let mut on = vec![(34, first)];
        if !counts {
            on.push((34, main));
        }
        assert_eq!(gates(&run.hub), on, "{path}");
        run.running.stop().await?;
    }
    Ok(())
}

/// Two other units land during the build of the third.
#[tokio::test]
async fn a_pass_counts_that_comes_after_another_unit_landed() -> Result<()> {
    for restart in [false, true] {
        let mut run = asked(Work::Slow("builder"), THREE, 6).await?;
        run.until(|hub| landings(hub).len() == 2).await?;
        if restart {
            run = run.restarted().await?;
        }
        finish(&run, "builder", Work::Pass).await?;
        run.until_or_refused(|hub| landings(hub).len() == 3).await?;
        assert_eq!(sorted(landings(&run.hub)), [34, 35, 36]);
        let first = &run.fleet.rig.staged.main;
        assert_eq!(gates(&run.hub), [34, 35, 36].map(|pr| (pr, first.clone())));
        run.running.stop().await?;
    }
    Ok(())
}

/// Two have landed, and the third gate is still under way when the lander stops.
#[tokio::test]
async fn a_restart_between_the_gates_repeats_none() -> Result<()> {
    let run = asked(Work::Slow("builder"), THREE, 6).await?;
    run.until(|hub| landings(hub).len() == 2).await?;
    let main = run.fleet.on(MAIN).await?;
    let before = told(&run.hub, 36).len();
    let run = run.restarted().await?;
    let asked = |m: &Message| m.body["main"] == json!(main) && row(m, 5).1.contains(" asked");
    run.until(|hub| told(hub, 36)[before..].iter().any(asked))
        .await?;
    let first = &run.fleet.rig.staged.main;
    assert_eq!(gates(&run.hub), [34, 35, 36].map(|pr| (pr, first.clone())));
    assert_eq!(sorted(landings(&run.hub)), [34, 35]);
    run.running.stop().await?;
    Ok(())
}

/// With 1 only the first in line has a gate. The figure is read on the running service.
#[tokio::test]
async fn the_figure_says_how_many_gates_there_are_at_once() -> Result<()> {
    let run = asked(Work::Silent, THREE, 1).await?;
    run.until(|hub| (34..=36).all(|pr| !told(hub, pr).is_empty()))
        .await?;
    let of = |hub: &MemoryHub| gates(hub).into_iter().map(|g| g.0).collect::<Vec<_>>();
    // The first is asked for at the end of the look that tells of all three.
    run.until(|hub| !gates(hub).is_empty()).await?;
    assert_eq!(of(&run.hub), [34]);
    figure(&run.fleet, 2)?;
    run.until(|hub| gates(hub).len() > 1).await?;
    assert_eq!(of(&run.hub), [34, 35]);
    figure(&run.fleet, 6)?;
    run.until(|hub| gates(hub).len() > 2).await?;
    assert_eq!(of(&run.hub), [34, 35, 36]);
    run.running.stop().await?;
    Ok(())
}

/// Each has its gate at once. The landing of one asks for that of the other again.
#[tokio::test]
async fn two_asks_of_one_unit_land_with_one_gate_more() -> Result<()> {
    let files = ["units/demo/src/a", "units/demo/src/b", "units/next/src/a"];
    let run = asked(Work::Together(3), files, 6).await?;
    run.until_or_refused(|hub| landings(hub).len() == 3).await?;
    assert_eq!(sorted(landings(&run.hub)), [34, 35, 36]);
    let (all, first) = (gates(&run.hub), &run.fleet.rig.staged.main);
    assert_eq!(all[..3], [34, 35, 36].map(|pr| (pr, first.clone())));
    assert_eq!(all.len(), 4, "{all:?}");
    assert!(all[3].0 != 36 && all[3].1 != *first, "{all:?}");
    run.running.stop().await?;
    Ok(())
}
