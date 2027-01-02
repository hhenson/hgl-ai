//! The gates of several asks at once, and one that counts on a later `main`
//! (hgl-ai#4751), from real Git against played peers.
use super::matrix::rig_with;
use super::repository::with_text;
use super::*;

mod stack;

/// The review asks for the current main, which each landing moves. It is not the
/// matter here, so the settings waive it.
fn units() -> String {
    let row = |unit| format!("[github.gate.demo.units.{unit}]\nverdicts=['linux-x86_64']\n");
    let rows = ["builder", "checks", "demo", "install", "next", "rules"]
        .map(row)
        .concat();
    format!("tiers.2.review_receipt=false\n{rows}")
}

/// A lander whose every wait between two looks is over at once.
pub(super) struct Run {
    pub fleet: Fleet,
    pub hub: MemoryHub,
    pub idle: Arc<Idle>,
    pub lander: Arc<Lander>,
    pub running: Running,
}

impl Run {
    /// Run the landing loops until `done`, then drop them as a crash would.
    pub async fn until(&self, done: impl Fn(&MemoryHub) -> bool) -> Result<()> {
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

    pub async fn restarted(self) -> Result<Self> {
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

async fn set_up(rig: Rig, work: Work, gates: u32) -> Result<(Fleet, MemoryHub, Arc<Idle>)> {
    let clock = ScriptedClock::at_epoch();
    let idle = Arc::new(Idle::default());
    let hub = memory(Watched(clock.clone(), seconds(RETRY), idle.clone()));
    let of = hub.clone();
    let connect: Connect = Box::new(move |who| Arc::new(of.connect(who)));
    let fleet = Fleet::of(connect, clock, work, rig, &units()).await?;
    figure(&fleet, gates)?;
    Ok((fleet, hub, idle))
}

/// Three pull requests from 34 on that write these files, each asked for, and the
/// lander with this figure.
pub(super) async fn asked(work: Work, files: [&str; 3], gates: u32) -> Result<Run> {
    let rig = rig_with(&CHECKS, &[(files[0], "2\n")]).await?;
    let set = set_up(rig, work, gates).await?;
    asked_of(set, &files, "").await
}

/// The same with as many files, for the first of which the pull request is there. Its
/// facts of the kind `late` are not told.
async fn asked_of(set: (Fleet, MemoryHub, Arc<Idle>), files: &[&str], late: &str) -> Result<Run> {
    Ok(split_asks(set, files, late, files.len(), None).await?.0)
}

async fn split_asks(
    set: (Fleet, MemoryHub, Arc<Idle>),
    files: &[&str],
    late: &str,
    first: usize,
    shared: Option<&str>,
) -> Result<(Run, Vec<Draft>)> {
    split_asks_with_parent(set, files, late, first, shared, None).await
}

async fn split_asks_with_parent(
    (fleet, hub, idle): (Fleet, MemoryHub, Arc<Idle>),
    files: &[&str],
    late: &str,
    first: usize,
    shared: Option<&str>,
    second_parent: Option<&str>,
) -> Result<(Run, Vec<Draft>)> {
    let s = &fleet.rig.staged;
    let ws = &fleet.rig.primary;
    // As the lander saves it when it first sees the head.
    let own = fleet.hub("lander");
    let mut seen = own.doc_get(VISITS).await?.unwrap();
    for pr in (36..).take(files.len().saturating_sub(2)) {
        let mut row = seen.value["seen"]["34"].clone();
        row["visit"] = json!(visit_of(&fleet.rig.visit, pr));
        seen.value["seen"][pr.to_string()] = row;
    }
    own.doc_update(VISITS, seen.value, seen.revision).await?;
    let facts = fleet.facts().await?;
    let told = facts.iter().filter(|m| m.env.kind != late).cloned();
    fleet.publish(&told.collect::<Vec<_>>()).await?;
    let mut asks = vec![fleet.landing()];
    for (n, file) in (1..).zip(&files[1..]) {
        let pr = 34 + n;
        // Another text than each other has at the same path.
        let parent = match (n, second_parent) {
            (1, Some(parent)) => parent,
            _ => &s.main,
        };
        let mut head = with_text(ws, parent, file, &format!("{pr}\n")).await?;
        if let Some(path) = shared {
            head = with_text(ws, &head, path, "new\n").await?;
        }
        let name = format!("refs/pull/{pr}/head");
        ws.run_checked(&["update-ref", &name, &head], None, None)
            .await?;
        fleet.publish(&for_other(&facts, &s.head, &head, n)).await?;
        let mut ask = fleet.landing_of(&format!("land-{pr}"), pr, &head);
        ask.about.as_mut().unwrap().issue = Some(12 + n);
        asks.push(ask);
    }
    let (lander, running) = fleet.start(fleet.site()).await?;
    let later = asks.split_off(first);
    for ask in asks {
        let reply = fleet.ask("coordinator", ask).await?;
        assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    }
    Ok((
        Run {
            fleet,
            hub,
            idle,
            lander,
            running,
        },
        later,
    ))
}

pub(super) const THREE: [&str; 3] = [
    "units/demo/src/a",
    "units/next/src/a",
    "units/builder/src/a",
];

/// Files of `builder` that are an input of the gate of `demo`, and of that of `next`. Neither
/// unit is an input of the gate of `builder`.
const DEMO_PLAN: &str = "units/builder/plans/demo/demo/a";
const NEXT_PLAN: &str = "units/builder/plans/demo/next/a";

/// The unit `checks` on `main`.
const CHECKS: [(&str, &str); 3] = [
    (
        "units/checks/unit.toml",
        "name='checks'\nplatforms=['linux-x86_64']\n",
    ),
    ("units/checks/recipe.toml", TESTS),
    ("units/checks/tests.toml", TESTS),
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

/// Independent ones land as their passes come in.
fn landed_set(hub: &MemoryHub) -> Vec<u64> {
    let mut all = landings(hub);
    all.sort();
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
    assert_eq!(landed_set(hub), [34, 35, 36]);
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

/// A commit that also has this path, which Git does not need to be UTF-8.
async fn with_path(ws: &GitWorkspace, parent: &str, path: &[u8]) -> Result<String> {
    let blob = ws.run_checked(&["hash-object", "-w", "--stdin"], None, Some(b"3\n"));
    let blob = blob.await?;
    let row = [format!("100644 {}\t", blob.trim()).as_bytes(), path, b"\0"].concat();
    with_index_row(ws, parent, &row, "moved").await
}

async fn with_index_row(
    ws: &GitWorkspace,
    parent: &str,
    row: &[u8],
    message: &str,
) -> Result<String> {
    ws.run_checked(&["read-tree", parent], None, None).await?;
    ws.run_checked(&["update-index", "-z", "--index-info"], None, Some(row))
        .await?;
    let tree = ws.run_checked(&["write-tree"], None, None).await?;
    let who = CommitIdentity {
        name: "test".into(),
        email: "test@example.invalid".into(),
    };
    ws.commit_tree(tree.trim(), &[parent], message, &who, Time::UNIX_EPOCH)
        .await
}

/// `main` gets this path while the one gate, of this unit, is under way, and the loops
/// stop. Gives `main` before and after.
async fn moved(unit: &'static str, path: &[u8]) -> Result<(Run, [String; 2])> {
    let manifest = "name='install'\nplatforms=['linux-x86_64']\n";
    let mut more = vec![
        ("units/install/unit.toml", manifest),
        ("units/install/recipe.toml", TESTS),
        ("units/install/tests.toml", TESTS),
        ("units/rules/unit.toml", "name='rules'\n"),
    ];
    more.extend(CHECKS);
    let file = format!("units/{unit}/src/a");
    let rig = rig_with(&more, &[(file.as_str(), "2\n")]).await?;
    let (fleet, hub, idle) = set_up(rig, Work::Slow(unit), 6).await?;
    let mut facts = fleet.facts().await?;
    if std::str::from_utf8(path).is_err() {
        // The check whether a review of an earlier main holds reads the paths too, and
        // fails. The settings need no review, so none is there and the gate is alone.
        facts.retain(|m| m.env.kind != "evt.roles.receipt");
    }
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let reply = fleet.ask("coordinator", fleet.landing()).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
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
    let main = with_path(ws, &first, path).await?;
    ws.run_checked(&["update-ref", MAIN, &main], None, None)
        .await?;
    Ok((run, [first, main]))
}

/// The builder and the tester end the first gate of this unit.
async fn finish(run: &Run, unit: &str, work: Work) -> Result<()> {
    finish_as(run, unit, work, None).await
}

/// The same, where the build states this tree.
async fn finish_as(run: &Run, unit: &str, work: Work, tree: Option<String>) -> Result<()> {
    let fleet = &run.fleet;
    let mut gates = stated(&run.hub, GATE).into_iter();
    let m = gates.find(|m| m.body["unit"] == unit).unwrap();
    let [id, base, head] = ["id", "base", "head"].map(|k| m.body[k].as_str().unwrap());
    let own = fleet.rig.primary.merge_tree(base, head).await?.unwrap();
    let tree = tree.unwrap_or(own);
    let (builder, tester) = (fleet.hub("builder"), fleet.hub("tester"));
    answer_gate(builder.as_ref(), tester.as_ref(), work, &m, id, &tree).await
}

/// The builder and the tester end the newest gate of this pull request.
async fn end(run: &Run, pr: u64, work: Work) -> Result<()> {
    let all = stated(&run.hub, GATE);
    let m = all.iter().rfind(|m| m.body["issue"] == pr).unwrap();
    let [id, base, head] = ["id", "base", "head"].map(|k| m.body[k].as_str().unwrap());
    let tree = run.fleet.rig.primary.merge_tree(base, head).await?.unwrap();
    let (builder, tester) = (run.fleet.hub("builder"), run.fleet.hub("tester"));
    answer_gate(builder.as_ref(), tester.as_ref(), work, m, id, &tree).await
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
        ("demo", "units/builder/plans/hgl-ai/demo/tests.toml", true),
        ("install", "units/rules/unit.toml", true),
        ("demo", "units/rules/unit.toml", false),
        ("demo", "units/next/src/b", false),
        ("demo", "docs/a", false),
        ("demo", "design/v3/a.md", false),
        // The gate of the checks reads the whole tree (hgl-ai#6035).
        ("checks", "units/next/src/b", true),
        ("checks", "docs/a", true),
    ] {
        let (run, [first, main]) = moved(unit, path.as_bytes()).await?;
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
    let other = || Some("e".repeat(40));
    for (path, tree, counts) in [
        ("units/next/src/b", None, true),
        ("units/checks/src/a", None, false),
        // It counts, but the build is not known to be of it.
        ("units/next/src/b", other(), false),
    ] {
        let (run, [first, main]) = moved("demo", path.as_bytes()).await?;
        finish_as(&run, "demo", Work::BuildFails, tree).await?;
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

/// The paths between the two cannot be read, and those of the change can.
#[tokio::test]
async fn a_main_that_cannot_be_compared_stops_no_gate_on_the_next() -> Result<()> {
    let (run, [first, main]) = moved("demo", b"units/next/src/\xff").await?;
    run.until(|hub| under_way(hub, 34, &main)).await?;
    assert_eq!(gates(&run.hub), [(34, first), (34, main)]);
    run.running.stop().await?;
    Ok(())
}

/// This pull request has its pass, and waits for the gate of `first`.
fn behind(hub: &MemoryHub, pr: u64, first: u64) -> bool {
    let ahead = format!("#{first} is ahead");
    let waits = |m: &Message| row(m, 1).1.contains(&ahead) && row(m, 5).0 == "holds";
    told(hub, pr).iter().any(waits)
}

/// The gates of the second and the third are in before that of the first, whose own is not
/// asked for again.
#[tokio::test]
async fn independent_units_pass_one_whose_gate_is_under_way() -> Result<()> {
    let run = asked(Work::Slow("demo"), THREE, 6).await?;
    run.until_or_refused(|hub| landings(hub).len() == 2).await?;
    assert_eq!(landed_set(&run.hub), [35, 36]);
    let main = run.fleet.on(MAIN).await?;
    run.until_or_refused(|hub| under_way(hub, 34, &main))
        .await?;
    finish(&run, "demo", Work::Pass).await?;
    run.until_or_refused(|hub| landings(hub).len() == 3).await?;
    assert_eq!(landings(&run.hub)[2], 34);
    let first = &run.fleet.rig.staged.main;
    assert_eq!(gates(&run.hub), [34, 35, 36].map(|pr| (pr, first.clone())));
    run.running.stop().await?;
    Ok(())
}

/// The second is of the unit of the first, and the third an input of its gate.
#[tokio::test]
async fn a_change_that_is_not_independent_does_not_pass_a_gate_under_way() -> Result<()> {
    let files = [THREE[0], "units/demo/src/b", DEMO_PLAN];
    let run = asked(Work::Slow("demo"), files, 6).await?;
    run.until(|hub| gates(hub).len() == 3).await?;
    end(&run, 35, Work::Pass).await?;
    run.until(|hub| !landings(hub).is_empty() || behind(hub, 35, 34) && behind(hub, 36, 34))
        .await?;
    assert!(landings(&run.hub).is_empty());
    end(&run, 34, Work::Pass).await?;
    // The landing made the pass of the second void.
    run.until_or_refused(|hub| gates(hub).len() == 4).await?;
    end(&run, 35, Work::Pass).await?;
    run.until_or_refused(|hub| landings(hub).len() == 3).await?;
    assert_eq!(landings(&run.hub), [34, 35, 36]);
    let asked: Vec<_> = gates(&run.hub).into_iter().map(|gate| gate.0).collect();
    assert_eq!(asked, [34, 35, 36, 35]);
    run.running.stop().await?;
    Ok(())
}

/// The third is independent of the first, but not of the second, which has its pass and
/// waits for the first.
#[tokio::test]
async fn one_that_waits_with_its_pass_is_not_passed_over_either() -> Result<()> {
    let files = [THREE[0], DEMO_PLAN, THREE[2]];
    let run = asked(Work::Slow("demo"), files, 6).await?;
    run.until(|hub| !landings(hub).is_empty() || behind(hub, 35, 34) && behind(hub, 36, 35))
        .await?;
    assert!(landings(&run.hub).is_empty());
    finish(&run, "demo", Work::Pass).await?;
    run.until_or_refused(|hub| landings(hub).len() == 3).await?;
    assert_eq!(landings(&run.hub), [34, 35, 36]);
    run.running.stop().await?;
    Ok(())
}

/// The second has no `tests.toml`, so no gate of it can be planned. The third is an input of
/// its gate, and independent of the first.
#[tokio::test]
async fn one_whose_gate_cannot_be_planned_holds_up_none_behind_a_gate_under_way() -> Result<()> {
    let files = [
        "units/demo/src/a",
        "units/install/src/a",
        "units/rules/src/a",
    ];
    let rules = [
        (
            "units/rules/unit.toml",
            "name='rules'\nplatforms=['linux-x86_64']\n",
        ),
        ("units/rules/recipe.toml", TESTS),
        ("units/rules/tests.toml", TESTS),
    ];
    let rig = rig_with(&rules, &[(files[0], "2\n")]).await?;
    let set = set_up(rig, Work::Slow("demo"), 6).await?;
    let run = asked_of(set, &files, "").await?;
    run.until_or_refused(|hub| !landings(hub).is_empty())
        .await?;
    assert_eq!(landings(&run.hub), [36]);
    let waits = told(&run.hub, 35).pop().unwrap();
    assert_eq!(
        row(&waits, 5),
        ("missing", "missing tests.toml in the merge")
    );
    for item in [1, 2, 3, 4, 6, 7] {
        assert_eq!(row(&waits, item).0, "holds", "{}", waits.body);
    }
    // The first was under way all the time, and lands by the same gate.
    finish(&run, "demo", Work::Pass).await?;
    run.until_or_refused(|hub| landings(hub).len() == 2).await?;
    assert_eq!(landings(&run.hub), [36, 34]);
    let first = &run.fleet.rig.staged.main;
    assert_eq!(gates(&run.hub), [34, 36].map(|pr| (pr, first.clone())));
    run.running.stop().await?;
    Ok(())
}

/// The builder never takes the gate of the first, so that is not under way. It does not keep
/// the only place either.
#[tokio::test]
async fn a_gate_that_no_builder_takes_holds_up_no_landing() -> Result<()> {
    for figure in [6, 1] {
        let run = asked(Work::Late("demo"), THREE, figure).await?;
        run.until_or_refused(|hub| landings(hub).len() == 2).await?;
        assert_eq!(landed_set(&run.hub), [35, 36], "{figure}");
        run.running.stop().await?;
    }
    Ok(())
}

/// The first has a gate on two platforms. The one is never taken, and the request for the
/// other is taken when it is sent again, before the first is due. Once that has passed, what
/// is left is not under way. The clock stands still, so it is not asked for again either.
#[tokio::test]
async fn a_gate_that_is_taken_in_part_does_not_keep_the_only_place() -> Result<()> {
    let run = asked(Work::LateAndLost("demo"), THREE, 1).await?;
    let (one, both) = ("['linux-x86_64']", "['macos-arm64','linux-x86_64']");
    let demo = |on: &str| format!("units.demo]\nverdicts={on}\n");
    let rows = units().replace(&demo(one), &demo(both));
    assert_ne!(rows, units());
    Fleet::rows(run.fleet.dir.path(), &rows)?;
    let main = run.fleet.rig.staged.main.clone();
    let act = async {
        run.hub.until(|hub| gates(hub).len() == 2).await;
        let news = threads(&run.fleet.facts().await?, "news", 0);
        run.fleet.publish(&[news]).await?;
        run.hub.until(|hub| under_way(hub, 34, &main)).await;
        end(&run, 34, Work::Pass).await?;
        run.hub.until(|hub| landings(hub).len() == 2).await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = run.lander.work() => panic!("{ended:?}"),
    }
    assert_eq!(landed_set(&run.hub), [35, 36]);
    let of_first = gates(&run.hub).iter().filter(|(pr, _)| *pr == 34).count();
    assert_eq!(of_first, 2);
    let waits = told(&run.hub, 34).pop().unwrap();
    assert!(row(&waits, 5).1.contains("macos-arm64: no build yet"));
    run.running.stop().await?;
    Ok(())
}

/// Both have their pass. The forge does not read the risk of the first again at its first
/// attempt, and the mark is not used up by that.
#[tokio::test]
async fn one_whose_attempt_stops_before_the_push_is_not_passed_over() -> Result<()> {
    let files = [THREE[0], "units/demo/src/b", THREE[1]];
    let run = asked(Work::Slow("demo"), files, 6).await?;
    run.until(|hub| gates(hub).len() == 3).await?;
    end(&run, 35, Work::Pass).await?;
    run.until_or_refused(|hub| behind(hub, 35, 34)).await?;
    // The reply does not name the pull request, and the result right before it does.
    let refuses = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (now, mut before) = (refuses.clone(), false);
    run.fleet.adaptor.on_result(move |doc| {
        let first = doc["pr"] == 34 && doc["read"]["refresh"]["asks"].is_array();
        now.store(first && !before, std::sync::atomic::Ordering::Relaxed);
        before |= first;
    });
    run.fleet.adaptor.on_reply(move |reply| {
        if refuses.load(std::sync::atomic::Ordering::Relaxed) {
            *reply = Some(Reply::refused("busy"));
        }
    });
    end(&run, 34, Work::Pass).await?;
    let of_demo = |hub: &MemoryHub| {
        let mut all = landings(hub);
        all.retain(|pr| *pr != 36);
        all
    };
    run.until_or_refused(|hub| !of_demo(hub).is_empty()).await?;
    assert_eq!(of_demo(&run.hub), [34]);
    let missed = |m: &Message| row(m, 1).1.contains("refused to refresh the risk: busy");
    assert!(told(&run.hub, 34).iter().any(missed));
    // The landing made the pass of the second void, as ever.
    run.until_or_refused(|hub| gates(hub).len() == 4).await?;
    end(&run, 35, Work::Pass).await?;
    run.until_or_refused(|hub| landings(hub).len() == 3).await?;
    assert_eq!(of_demo(&run.hub), [34, 35]);
    run.running.stop().await?;
    Ok(())
}

/// The builder took the gate of the first, and the lander has no reply that says so.
#[tokio::test]
async fn a_gate_whose_reply_was_lost_keeps_its_place() -> Result<()> {
    for built in [false, true] {
        let files = [THREE[0], THREE[1], DEMO_PLAN];
        let run = asked(Work::Lost("demo", built), files, 6).await?;
        run.until(|hub| landings(hub).len() > 1 || landings(hub) == [35] && behind(hub, 36, 34))
            .await?;
        assert_eq!(landings(&run.hub), [35], "built: {built}");
        finish(&run, "demo", Work::Pass).await?;
        run.until_or_refused(|hub| landings(hub).len() == 3).await?;
        assert_eq!(landings(&run.hub), [35, 34, 36], "built: {built}");
        run.running.stop().await?;
    }
    Ok(())
}

/// The first, which no builder takes, is asked for again and has no place. The gate of the
/// second runs since before the figure fell, and has the only one.
#[tokio::test]
async fn a_running_gate_keeps_its_place_when_the_figure_falls() -> Result<()> {
    let files = [THREE[0], THREE[1], NEXT_PLAN];
    let run = asked(Work::LateAndSlow("demo", "next"), files, 3).await?;
    let of_first = |hub: &MemoryHub| gates(hub).iter().filter(|(pr, _)| *pr == 34).count();
    let lowered = std::cell::Cell::new(None);
    // The loops go on over the change. A round looks at every ask before it sends, so
    // the second request after it comes from a round that had the new figure.
    run.until(|hub| {
        if lowered.get().is_none() && behind(hub, 36, 35) {
            figure(&run.fleet, 1).unwrap();
            lowered.set(Some(of_first(hub)));
        }
        let looked = lowered.get().is_some_and(|n| of_first(hub) >= n + 2);
        looked || !landings(hub).is_empty()
    })
    .await?;
    assert!(landings(&run.hub).is_empty());
    finish(&run, "next", Work::Pass).await?;
    run.until_or_refused(|hub| landings(hub).len() == 2).await?;
    assert_eq!(landings(&run.hub), [35, 36]);
    run.running.stop().await?;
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
        assert_eq!(landed_set(&run.hub), [34, 35, 36]);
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
    assert_eq!(landed_set(&run.hub), [34, 35]);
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
    let files = [THREE[0], "units/demo/src/b", DEMO_PLAN];
    let run = asked(Work::Together(3), files, 6).await?;
    run.until_or_refused(|hub| landings(hub).len() == 3).await?;
    assert_eq!(landings(&run.hub), [34, 35, 36]);
    let first = run.fleet.rig.staged.main.clone();
    let next = stated(&run.hub, LANDED)[0].body["merge"]["merge_commit"].clone();
    let next = next.as_str().unwrap().to_owned();
    let mut on = [34, 35, 36].map(|pr| (pr, first.clone())).to_vec();
    on.push((35, next));
    assert_eq!(gates(&run.hub), on);
    // Nothing is staged ahead without the figure `stack_ahead`.
    assert_eq!(stack::kept(&run).await?, [""; 0]);
    run.running.stop().await?;
    Ok(())
}

mod train {
    //! Real judge and Git. Played builder, tester and receiver.
    use super::*;

    mod flow;
    mod live;
    mod recheck;
    mod red;
    mod replay;
    mod solo;
    mod trial;
    mod units;

    async fn caught_up(run: &Run) -> Result<()> {
        let tail = run.fleet.hub("lander").events_tail().await?.seq;
        run.hub
            .until(|hub| {
                hub.writes()
                    .iter()
                    .any(|w| w.name == EVIDENCE && w.value["through"].as_u64() >= Some(tail))
            })
            .await;
        Ok(())
    }

    async fn preview(run: &Run, expected: &[u64]) -> Result<Vec<Staged>> {
        caught_up(run).await?;
        let main = run.fleet.on(MAIN).await?;
        let members = run.lander.preview_train("demo").await?;
        let prs: Vec<_> = members.iter().map(|m| m.pr).collect();
        assert_eq!(
            prs,
            expected,
            "{:?}",
            stated(&run.hub, STATUS)
                .iter()
                .map(|m| &m.body)
                .collect::<Vec<_>>()
        );
        let rig = &run.fleet.rig;
        assert!(gates(&run.hub).is_empty());
        assert!(attempts(&rig.primary).is_empty());
        assert!(stated(&run.hub, REFUSED).is_empty());
        assert!(landings(&run.hub).is_empty());
        assert_eq!(run.fleet.on(MAIN).await?, main);
        let mut parent = &main;
        let who = CommitIdentity {
            name: "hgl-ai lander".into(),
            email: "lander@hgl-ai.invalid".into(),
        };
        for (i, m) in members.iter().enumerate() {
            let head = run.fleet.on(&format!("refs/pull/{}/head", m.pr)).await?;
            assert_eq!((&m.main, &m.head), (parent, &head));
            let args = [
                &format!("--attr-source={parent}")[..],
                "merge-tree",
                "--write-tree",
                "--no-messages",
                parent,
                &head,
            ];
            let tree = rig.primary.run_checked(&args, None, None).await?;
            assert_eq!(m.tree, tree.trim());
            let subject = format!("Batch: merge #{} at {head}\n", m.pr);
            let merge = rig
                .primary
                .commit_tree(&m.tree, &[parent, &head], &subject, &who, Time::UNIX_EPOCH)
                .await?;
            assert_eq!(m.merge, merge);
            parent = &m.merge;
            let status = told(&run.hub, m.pr).pop().unwrap();
            assert_eq!(status.body["main"], main);
            assert_eq!(status.body["outcome"], "not_ready");
            assert_eq!(row(&status, 5), ("missing", "waiting for the train gate"));
            let tip = &members.last().unwrap().merge;
            let line = format!(
                "train member {} of {} on {}, tip {tip}",
                i + 1,
                members.len(),
                m.main
            );
            assert_eq!(row(&status, 9), ("holds", line.as_str()));
        }
        Ok(members)
    }

    async fn repository(files: &[&str], first: usize) -> Result<(Run, Vec<Draft>)> {
        repository_with(TESTS, files, first).await
    }

    async fn repository_with(
        tests: &str,
        files: &[&str],
        first: usize,
    ) -> Result<(Run, Vec<Draft>)> {
        repository_play(tests, files, first, Work::Slow("repository")).await
    }

    async fn repository_play(
        tests: &str,
        files: &[&str],
        first: usize,
        work: Work,
    ) -> Result<(Run, Vec<Draft>)> {
        repository_sharing(tests, files, first, work, None).await
    }

    async fn repository_sharing(
        tests: &str,
        files: &[&str],
        first: usize,
        work: Work,
        shared: Option<&str>,
    ) -> Result<(Run, Vec<Draft>)> {
        let paths = std::iter::once(files[0]).chain(shared).collect::<Vec<_>>();
        let rig = super::super::repository::change_with(tests, "", None, &paths).await?;
        repository_rig(rig, files, first, work, shared).await
    }

    async fn repository_rig(
        rig: Rig,
        files: &[&str],
        first: usize,
        work: Work,
        shared: Option<&str>,
    ) -> Result<(Run, Vec<Draft>)> {
        let set = set_up(rig, work, 6).await?;
        let rows = "tiers.2.review_receipt=false\n[github.gate.demo.units.repository]\nverdicts=['linux-x86_64','macos-arm64']\n";
        Fleet::rows(set.0.dir.path(), rows)?;
        let (run, later) = split_asks(set, files, "", first, shared).await?;
        caught_up(&run).await?;
        Ok((run, later))
    }

    #[tokio::test]
    async fn mixed_release_and_pr_triggers_split_before_dispatch_in_either_order() -> Result<()> {
        const PLAN: &str = "repo='demo'\n[release]\npaths=['docs/releases']\nsteps=['night']\n\
            [[step]]\nname='pr'\non=['pull-request']\nrun='check-pr'\n\
            [[step]]\nname='night'\non=['nightly']\nrun='check-night'\n";
        const NIGHT: Work = Work::Planned(PLAN, &[("pr", true), ("night", false)]);
        const PR: Work = Work::Planned(PLAN, &[("pr", false), ("night", true)]);
        let (code, cut) = ("src/change", "docs/releases/cut");
        for (files, plans) in [([code, cut], [PR, NIGHT]), ([cut, code], [NIGHT, PR])] {
            let (run, _) = repository_with(PLAN, &files, 2).await?;
            for (i, work) in plans.into_iter().enumerate() {
                let (members, passed) = run.lander.preview_train_gate("demo").await?;
                assert!(!passed);
                assert_eq!(members.len(), 1, "{files:?}");
                let tip = &members[0];
                assert_eq!(tip.pr, 34 + i as u64);
                let requests = stated(&run.hub, GATE);
                assert_eq!(requests.len(), 2 * (i + 1));
                answer_tip(&run, tip, work).await?;
                assert!(run.lander.exercise_train("demo").await?);
                assert_eq!(run.fleet.on(MAIN).await?, tip.merge);
            }
            assert_eq!(landings(&run.hub), [34, 35]);
            run.running.stop().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_missing_saved_train_requires_whole_mark_repair_before_publication() -> Result<()> {
        use super::super::queue_renew::{done, edit, renewal};
        for landed in [false, true] {
            let (run, members) = dispatched(true).await?;
            let hub = run.fleet.hub("lander");
            if landed {
                let mut journal = Journal::acquire(hub.clone(), "demo", "first", TTL).await?;
                assert!(
                    journal
                        .recover(&run.fleet.rig.restart().await?)
                        .await?
                        .is_some()
                );
                run.fleet.clock.advance(TTL);
            }
            let (at, _) = edit(&run.fleet, |raw| {
                assert_eq!(
                    raw["attempt"]["state"],
                    if landed { "Landed" } else { "Dispatched" }
                );
                assert!(
                    raw["attempt"]
                        .as_object_mut()
                        .unwrap()
                        .remove("train")
                        .is_some()
                );
                assert_eq!(raw["train_gate"]["members"].as_array().unwrap().len(), 3);
            })
            .await?;
            let error = Journal::acquire(hub, "demo", "again", TTL)
                .await
                .err()
                .expect("a damaged train must not resume as a singleton");
            assert!(error.to_string().contains("train gate"), "{error:#}");
            assert!(landings(&run.hub).is_empty());
            let run = run.restarted().await?;
            done(renewal(&run.fleet, at).await?);
            assert_eq!(landings(&run.hub), [34, 35, 36]);
            for (event, member) in stated(&run.hub, LANDED).iter().zip(&members) {
                assert_eq!(event.body["merge"]["merge_commit"], member.merge);
                assert_eq!(event.body["merge"]["resulting_main"], members[2].merge);
            }
            assert_eq!(run.fleet.asks().await?, json!([]));
            assert!(attempts(&run.fleet.rig.primary).is_empty());
            run.running.stop().await?;
        }
        Ok(())
    }

    const PASS: Work = Work::Planned(TESTS, &[("unit", false)]);

    async fn pass_tip(run: &Run, tip: &Staged) -> Result<()> {
        answer_tip(run, tip, PASS).await?;
        Ok(())
    }

    async fn answer_tip(run: &Run, tip: &Staged, work: Work) -> Result<Vec<Message>> {
        answer_at(run, tip, work, 2).await
    }

    /// A probe is on the failed platform alone.
    async fn answer_probe(run: &Run, tip: &Staged, work: Work) -> Result<Vec<Message>> {
        answer_at(run, tip, work, 1).await
    }

    async fn answer_at(run: &Run, tip: &Staged, work: Work, jobs: usize) -> Result<Vec<Message>> {
        let requests: Vec<_> = trial::requests(run)
            .into_iter()
            .filter(|m| m.body["head"] == tip.merge)
            .collect();
        assert_eq!(requests.len(), jobs);
        answer_jobs(run, &requests, &tip.tree, work).await?;
        Ok(requests)
    }

    async fn answer_jobs(run: &Run, jobs: &[Message], tree: &str, work: Work) -> Result<()> {
        for m in jobs {
            answer_gate(
                run.fleet.hub("builder").as_ref(),
                run.fleet.hub("tester").as_ref(),
                work,
                m,
                m.body["id"].as_str().unwrap(),
                tree,
            )
            .await?;
        }
        caught_up(run).await
    }

    #[tokio::test]
    async fn a_request_refused_twice_blames_nobody_and_waits_for_a_person() -> Result<()> {
        let (run, _) = repository_play(TESTS, &["src/a"], 1, Work::Refused).await?;
        assert!(!run.lander.exercise_train("demo").await?);
        run.fleet.clock.advance(seconds(RETRY));
        assert!(!run.lander.exercise_train("demo").await?);
        for _ in 0..2 {
            run.fleet.clock.advance(seconds(RETRY));
            let why = run.lander.exercise_train("demo").await.unwrap_err();
            let why = format!("{why:#}");
            assert!(why.contains("the train waits for a person"), "{why}");
            assert_eq!(stated(&run.hub, GATE).len(), 4);
        }
        assert!(stated(&run.hub, REFUSED).is_empty());
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_recorded_retry_outlives_lost_train_answers() -> Result<()> {
        use super::super::queue_renew::{done, edit, renewal};
        let (run, _) =
            repository_play(TESTS, &["src/a"], 1, Work::LateThenBuilt("repository")).await?;
        assert!(!run.lander.exercise_train("demo").await?);
        run.fleet.clock.advance(seconds(RETRY));
        assert!(!run.lander.exercise_train("demo").await?);
        run.hub
            .until(|h| stated(h, "evt.builder.built").len() == 2)
            .await;
        let (at, _) = edit(&run.fleet, |raw| raw["train_answers"] = json!(false)).await?;
        let run = run.restarted().await?;
        done(renewal(&run.fleet, at).await?);
        caught_up(&run).await?;
        assert!(!run.lander.exercise_train("demo").await?);
        assert_eq!(stated(&run.hub, GATE).len(), 4);
        assert!(stated(&run.hub, REFUSED).is_empty());
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn not_run_keeps_the_only_member_and_asks_for_both_jobs_again() -> Result<()> {
        let (run, _) = repository(&["src/a"], 1).await?;
        let (members, _) = run.lander.preview_train_gate("demo").await?;
        let jobs = answer_tip(&run, &members[0], Work::NotRun).await?;
        for job in &jobs {
            let key = format!("doc.builder.build.{}", job.body["id"].as_str().unwrap());
            let h = run.fleet.hub("builder");
            let mut doc = h.doc_get(&key).await?.unwrap();
            doc.value["status"] = json!("not-run");
            h.doc_update(&key, doc.value, doc.revision).await?;
        }
        assert!(!run.lander.exercise_train("demo").await?);
        // Not before the wait is over.
        assert_eq!(stated(&run.hub, GATE).len(), 2);
        let run = run.restarted().await?;
        caught_up(&run).await?;
        run.fleet.clock.advance(seconds(RETRY));
        assert!(!run.lander.exercise_train("demo").await?);
        let all = stated(&run.hub, GATE);
        assert_eq!(all.len(), 4);
        for (old, again) in jobs.iter().zip(&all[2..]) {
            assert_ne!(old.body["id"], again.body["id"]);
            for key in ["head", "platform"] {
                assert_eq!(old.body[key], again.body[key]);
            }
        }
        assert!(stated(&run.hub, REFUSED).is_empty());
        answer_jobs(&run, &all[2..], &members[0].tree, PASS).await?;
        assert!(run.lander.exercise_train("demo").await?);
        assert_eq!(landings(&run.hub), [34]);
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn overlaps_survive_a_later_dispatch() -> Result<()> {
        overlap_dispatch(false).await
    }

    #[tokio::test]
    async fn repaired_overlaps_survive_a_later_dispatch() -> Result<()> {
        overlap_dispatch(true).await
    }

    /// Two branches that made the same edit to x, and the passed gate of the first `asked`.
    async fn shared_edit(asked: usize) -> Result<(Run, Vec<Draft>, Vec<Staged>)> {
        let (run, later) = repository_sharing(
            TESTS,
            &["src/a", "src/b"],
            asked,
            Work::Slow("repository"),
            Some("src/x"),
        )
        .await?;
        let (all, _) = run.lander.preview_train_gate("demo").await?;
        assert_eq!(all.len(), asked);
        pass_tip(&run, &all[asked - 1]).await?;
        Ok((run, later, all))
    }

    // The second merge changes only b relative to the first merge, but
    // both branches made the same edit to x relative to the merge base.
    async fn identical_edit() -> Result<(Run, String)> {
        let (run, _, all) = shared_edit(2).await?;
        run.hub.cut(LANDED, 0);
        assert!(run.lander.exercise_train("demo").await.is_err());
        let doc = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
        assert_eq!(doc["attempt"]["train"]["overlaps"], json!([[34, 35]]));
        assert_eq!(doc["train_gate"]["members"][1]["overlaps"], json!([34]));
        Ok((run, all[1].merge.clone()))
    }

    async fn repair_overlap(run: Run) -> Result<Run> {
        use super::super::queue_renew::{done, edit, renewal};
        assert!(landings(&run.hub).is_empty());
        let (at, _) = edit(&run.fleet, |raw| {
            raw["attempt"]
                .as_object_mut()
                .unwrap()
                .remove("train")
                .unwrap();
        })
        .await?;
        let run = run.restarted().await?;
        done(renewal(&run.fleet, at).await?);
        assert_eq!(landings(&run.hub), [34, 35]);
        Ok(run)
    }

    #[tokio::test]
    async fn identical_edit_survives_mark_only_repair() -> Result<()> {
        let (run, tip) = identical_edit().await?;
        let run = repair_overlap(run).await?;
        let key = format!("doc.lander.overlaps.demo.{tip}");
        let proof = run.fleet.hub("lander").doc_get(&key).await?.unwrap().value;
        assert_eq!(proof["pairs"], json!([[34, 35]]));
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn identical_edit_cannot_be_cleared_from_the_saved_pairs() -> Result<()> {
        let (run, _) = identical_edit().await?;
        super::super::queue_renew::edit(&run.fleet, |raw| {
            raw["attempt"]["train"]["overlaps"] = json!([]);
        })
        .await?;
        let err = Journal::acquire(run.fleet.hub("lander"), "demo", "again", TTL)
            .await
            .err()
            .expect("lost admitted pair");
        assert!(err.to_string().contains("train gate"), "{err:#}");
        assert!(landings(&run.hub).is_empty());
        run.running.stop().await?;
        Ok(())
    }

    async fn overlap_dispatch(repair: bool) -> Result<()> {
        let (run, later) = repository(&["src/a", "src/a", "src/c"], 2).await?;
        let rig = &run.fleet.rig;
        let main = with_text(
            &rig.primary,
            &rig.staged.main,
            ".gitattributes",
            "src/a merge=union\n",
        )
        .await?;
        rig.primary
            .run_checked(&["update-ref", MAIN, &main], None, None)
            .await?;
        let (all, _) = run.lander.preview_train_gate("demo").await?;
        assert_eq!(all.len(), 2);
        pass_tip(&run, &all[1]).await?;
        let run = if repair {
            run.hub.cut(LANDED, 0);
            assert!(run.lander.exercise_train("demo").await.is_err());
            repair_overlap(run).await?
        } else {
            assert!(run.lander.exercise_train("demo").await?);
            run
        };
        dispatch_later(&run, later, 36).await?;
        let key = format!("doc.lander.overlaps.demo.{}", all[1].merge);
        let proof = run.fleet.hub("lander").doc_get(&key).await?.unwrap().value;
        assert_eq!(proof["pairs"], json!([[34, 35]]));
        for (i, m) in all.iter().enumerate() {
            assert_eq!(proof["members"][i]["merge"], m.merge);
            assert_eq!(proof["members"][i]["head"], m.head);
        }
        run.running.stop().await?;
        Ok(())
    }

    /// hgl-ai#7195: main holds the edit of x by the time that the second is judged.
    #[tokio::test]
    async fn a_change_joins_the_next_train_after_one_of_its_edits_landed() -> Result<()> {
        let (run, later, _) = shared_edit(1).await?;
        assert!(run.lander.exercise_train("demo").await?);
        assert_eq!(landings(&run.hub), [34]);
        dispatch_later(&run, later, 35).await?;
        assert_eq!(landings(&run.hub), [34, 35]);
        // The builder does not see x for the second, so it may not choose by path.
        let full = |m: &Message| m.body["full"] == true;
        let asked: Vec<_> = stated(&run.hub, GATE).iter().map(full).collect();
        assert_eq!(asked, [false, false, true, true]);
        run.running.stop().await?;
        Ok(())
    }

    /// All that #35 changes is in #34. The gate goes on without it, and it says so.
    #[tokio::test]
    async fn a_member_that_is_passed_over_keeps_its_reason_behind_the_gate() -> Result<()> {
        let (run, _) = repository_sharing(
            TESTS,
            &["src/a", "src/x", "src/c"],
            3,
            Work::Slow("repository"),
            Some("src/x"),
        )
        .await?;
        live::enable(&run, 16, 4)?;
        run.until(|hub| {
            told(hub, 35).last().is_some_and(|m| {
                let why = row(m, 5).1;
                why.contains("waiting for the preceding train to land")
                    && why.contains("its merge changes nothing")
            })
        })
        .await?;
        assert_eq!(live::saved_tip(&run).await?.pr, 36);
        assert!(stated(&run.hub, REFUSED).is_empty());
        run.running.stop().await?;
        Ok(())
    }

    async fn dispatch_later(run: &Run, later: Vec<Draft>, pr: u64) -> Result<()> {
        for ask in later {
            assert_eq!(
                run.fleet.ask("coordinator", ask).await?.state,
                Said::Accepted
            );
        }
        caught_up(run).await?;
        let (next, _) = run.lander.preview_train_gate("demo").await?;
        assert_eq!(next[0].pr, pr);
        pass_tip(run, &next[0]).await?;
        assert!(run.lander.exercise_train("demo").await?);
        Ok(())
    }

    #[tokio::test]
    async fn one_look_refuses_three_conflicts_and_gates_the_two_survivors() -> Result<()> {
        let files = ["src/a", "src/b", "src/c", "src/d", "src/e"];
        let (run, _) = repository(&files, files.len()).await?;
        let rig = &run.fleet.rig;
        let ws = &rig.primary;
        let mut main = rig.staged.main.clone();
        for path in [files[0], files[2], files[4]] {
            main = with_text(ws, &main, path, "on main\n").await?;
        }
        ws.run_checked(&["update-ref", MAIN, &main], None, None)
            .await?;
        // A conflict must skip the visit question even on a newly reported head.
        let own = run.fleet.hub("lander");
        let mut visits = own.doc_get(VISITS).await?.unwrap();
        for pr in ["34", "36", "38"] {
            visits.value["seen"][pr]["told"] = json!(0);
        }
        own.doc_update(VISITS, visits.value, visits.revision)
            .await?;
        let questions = ws.path().join("hooks/questions");
        std::fs::write(&questions, "")?;
        let (members, passed) = run.lander.preview_train_gate("demo").await?;
        assert!(!passed);
        assert_eq!(members.iter().map(|m| m.pr).collect::<Vec<_>>(), [35, 37]);
        assert_eq!(members[0].main, main);
        assert_eq!(members[1].main, members[0].merge);
        // The two are asked side by side, so either can come first.
        let asked = std::fs::read_to_string(questions)?;
        let mut asked: Vec<_> = asked.lines().collect();
        asked.sort_unstable();
        assert_eq!(asked, ["35", "37"]);
        let refusals = stated(&run.hub, REFUSED);
        assert_eq!(refusals.len(), 3);
        for (event, pr) in refusals.iter().zip([34, 36, 38]) {
            assert_eq!(event.body["kind"], "CONFLICT");
            assert!(event.body.get("blocking_member").is_none());
            assert_eq!(event.body["main"], main);
            assert_eq!(
                event.body["line"],
                format!("demo#{pr}: the head conflicts with main CONFLICT")
            );
        }
        let jobs = stated(&run.hub, GATE);
        assert_eq!(jobs.len(), 2);
        assert!(jobs.iter().all(|m| m.body["head"] == members[1].merge));
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_conflicting_head_that_holds_a_newer_main_only_waits_itself() -> Result<()> {
        let (run, _) = repository(&["src/a", "src/b"], 2).await?;
        let rig = &run.fleet.rig;
        let ws = &rig.primary;
        let main = with_text(ws, &rig.staged.main, "src/a", "on main\n").await?;
        ws.run_checked(&["update-ref", MAIN, &main], None, None)
            .await?;
        // The saved record knows a main that this read of the forge lacks.
        let own = run.fleet.hub("lander");
        let made = own.stream_state("evt.>").await?.created;
        own.doc_create(
            "doc.lander.byhand.demo",
            json!({"made": made, "through": 0, "mains": [rig.staged.head]}),
        )
        .await?;
        let questions = ws.path().join("hooks/questions");
        std::fs::write(&questions, "")?;
        let (members, _) = run.lander.preview_train_gate("demo").await?;
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].pr, 35);
        assert_eq!(stated(&run.hub, GATE).len(), 2);
        assert!(stated(&run.hub, REFUSED).is_empty());
        let status = told(&run.hub, 34).pop().unwrap();
        let (state, why) = row(&status, 1);
        assert_eq!(state, "missing");
        assert!(why.contains("which a merge left as main"), "{why}");
        assert_eq!(std::fs::read_to_string(questions)?, "35\n");
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_queued_tree_id_does_not_hide_a_moved_pull_head() -> Result<()> {
        let (run, _) = repository(&["src/a"], 0).await?;
        let rig = &run.fleet.rig;
        // Fetching main puts this object in the workspace, but it is no commit.
        let tree = rig.primary.tree_of(&rig.staged.main).await?;
        let ask = run.fleet.landing_of("land-tree", 34, &tree);
        assert_eq!(
            run.fleet.ask("coordinator", ask).await?.state,
            Said::Accepted
        );
        caught_up(&run).await?;
        assert!(!run.lander.exercise_train("demo").await?);
        let refusals = stated(&run.hub, REFUSED);
        assert_eq!(refusals.len(), 1);
        assert_eq!(refusals[0].body["kind"], "BLOCKED");
        assert_eq!(run.fleet.asks().await?, json!([]));
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn standalone_head_move_and_main_conflict_end_the_entry() -> Result<()> {
        for (name, kind) in [("refs/pull/34/head", "BLOCKED"), (MAIN, "CONFLICT")] {
            let (run, _) = repository(&["src/a"], 1).await?;
            let rig = &run.fleet.rig;
            let next = with_text(&rig.primary, &rig.staged.main, "src/a", "other\n").await?;
            rig.primary
                .run_checked(&["update-ref", name, &next], None, None)
                .await?;
            assert!(!run.lander.exercise_train("demo").await?);
            let refusals = stated(&run.hub, REFUSED);
            assert_eq!(refusals.len(), 1, "{:?}", told(&run.hub, 34));
            assert_eq!(refusals[0].body["kind"], kind);
            assert_eq!(run.fleet.asks().await?, json!([]));
            assert!(stated(&run.hub, GATE).is_empty());
            run.running.stop().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn replacing_the_build_also_retires_its_failed_test() -> Result<()> {
        let (run, _) = repository(&["crates/compile/src/a", "src/b"], 2).await?;
        let (all, _) = run.lander.preview_train_gate("demo").await?;
        let jobs = stated(&run.hub, GATE);
        let builder = run.fleet.hub("builder");
        let tester = run.fleet.hub("tester");
        for (m, work) in jobs.iter().zip([Work::TestsFail, Work::BuildFails]) {
            let id = m.body["id"].as_str().unwrap();
            answer_gate(builder.as_ref(), tester.as_ref(), work, m, id, &all[1].tree).await?;
            if work == Work::TestsFail {
                let key = format!("doc.builder.build.{id}");
                let mut doc = builder.doc_get(&key).await?.unwrap();
                doc.value["replaced"] = json!("20261218-010000-000004");
                builder.doc_update(&key, doc.value, doc.revision).await?;
            }
        }
        let run = run.restarted().await?;
        caught_up(&run).await?;
        assert!(!run.lander.exercise_train("demo").await?);
        assert!(stated(&run.hub, REFUSED).is_empty());
        let doc = run.fleet.hub("lander").doc_get(KEY).await?.unwrap();
        let failure = &doc.value["train_gate"]["search"]["failure"];
        assert_eq!(failure["build"], jobs[1].body["id"]);
        assert!(failure["run"].is_null());
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_sibling_before_its_event_cannot_be_ignored() -> Result<()> {
        let (run, _) = repository(&["crates/compile/src/a", "crates/other/src/b"], 2).await?;
        let (all, _) = run.lander.preview_train_gate("demo").await?;
        let jobs = stated(&run.hub, GATE);
        let builder = run.fleet.hub("builder");
        let tester = run.fleet.hub("tester");
        let answer = |i: usize| {
            let m = &jobs[i];
            answer_gate(
                builder.as_ref(),
                tester.as_ref(),
                Work::BuildFails,
                m,
                m.body["id"].as_str().unwrap(),
                &all[1].tree,
            )
        };
        answer(0).await?;
        run.hub.cut("evt.builder.built", 0);
        assert!(answer(1).await.is_err());
        caught_up(&run).await?;
        assert!(!run.lander.exercise_train("demo").await?);
        assert!(stated(&run.hub, REFUSED).is_empty());
        let key = format!("doc.builder.build.{}", jobs[1].body["id"].as_str().unwrap());
        let mut doc = builder.doc_get(&key).await?.unwrap();
        doc.value["steps"][0]["name"] = json!("other");
        let mut body = doc.value.clone();
        body.as_object_mut().unwrap().remove("asked");
        builder.doc_update(&key, doc.value, doc.revision).await?;
        builder
            .publish(
                Draft::new("evt.builder.built", body)
                    .v(2)
                    .about(jobs[1].env.about.clone().unwrap()),
            )
            .await?;
        caught_up(&run).await?;
        assert!(!run.lander.exercise_train("demo").await?);
        assert!(stated(&run.hub, REFUSED).is_empty());
        let doc = run.fleet.hub("lander").doc_get(KEY).await?.unwrap();
        assert_eq!(doc.value["train_gate"]["search"]["bad"], 2);
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_return_to_the_same_head_during_settlement_invalidates_the_refusal() -> Result<()> {
        let (run, _) = repository(&["crates/compile/a", "src/b"], 2).await?;
        let (all, _) = run.lander.preview_train_gate("demo").await?;
        answer_tip(&run, &all[1], Work::BuildFails).await?;
        let drain = run.hub.gate("newest:doc.builder.build.");
        let decision = run.lander.exercise_train("demo");
        tokio::pin!(decision);
        tokio::select! {
            ()=drain.reached()=> {
                let forge=run.fleet.hub("forge");
                for (push,head) in [(1001,&all[0].main),(1002,&all[0].head)] {
                    let mut about=run.fleet.landing().about.unwrap();
                    about.head=Some(head.clone());
                    let body=json!({"kind":"pull-request-synchronized","push":push});
                    forge.publish(Draft::new("evt.forge.pr",body).about(about)).await?;
                }
                drain.open();
            }
            result=&mut decision=>panic!("never checked sibling work: {result:?}"),
        }
        let err = decision.await.unwrap_err();
        assert!(
            err.to_string().contains("news during train decision"),
            "{err:#}"
        );
        assert!(stated(&run.hub, REFUSED).is_empty());
        assert!(
            run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value["train_gate"]["search"]
                .is_null()
        );
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn changed_upper_or_lower_evidence_restarts_the_full_gate() -> Result<()> {
        for lower in [false, true] {
            let (run, _) = repository(&["src/a", "src/b", "src/c", "src/d"], 4).await?;
            let (all, _) = run.lander.preview_train_gate("demo").await?;
            answer_tip(&run, &all[3], Work::BuildFails).await?;
            assert!(!run.lander.exercise_train("demo").await?);
            assert!(!run.lander.exercise_train("demo").await?);
            answer_probe(&run, &all[1], PASS).await?;
            if lower {
                assert!(!run.lander.exercise_train("demo").await?);
            }
            let jobs = stated(&run.hub, GATE);
            assert_eq!(jobs.len(), 3);
            let id = jobs[if lower { 2 } else { 0 }].body["id"].as_str().unwrap();
            let builder = run.fleet.hub("builder");
            let key = format!("doc.builder.build.{id}");
            let mut doc = builder.doc_get(&key).await?.unwrap();
            if lower {
                doc.value["replaced"] = json!("another");
            }
            builder.doc_update(&key, doc.value, doc.revision).await?;
            let run = run.restarted().await?;
            caught_up(&run).await?;
            assert!(!run.lander.exercise_train("demo").await?);
            assert!(stated(&run.hub, REFUSED).is_empty());
            let fresh = stated(&run.hub, GATE);
            assert_eq!(fresh.len(), 5);
            for m in &fresh[3..] {
                assert_eq!(m.body["head"], all[3].merge);
                assert!(jobs.iter().all(|old| old.env.id != m.env.id));
            }
            run.running.stop().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_step_with_the_name_of_a_members_crate_blames_nobody_without_a_build() -> Result<()> {
        let (run, later) = repository(
            &[
                "src/a",
                "src/b",
                "crates/compile/src/lib.rs",
                "src/d",
                "src/e",
                "src/f",
            ],
            5,
        )
        .await?;
        let (members, _) = run.lander.preview_train_gate("demo").await?;
        assert_eq!(members.len(), 5);
        let requests = stated(&run.hub, GATE);
        let failed = &requests[1];
        let id = failed.body["id"].as_str().unwrap();
        let builder = run.fleet.hub("builder");
        answer_gate(
            builder.as_ref(),
            run.fleet.hub("tester").as_ref(),
            Work::BuildFails,
            failed,
            id,
            &members[4].tree,
        )
        .await?;
        caught_up(&run).await?;
        assert!(!run.lander.exercise_train("demo").await?);
        assert!(stated(&run.hub, REFUSED).is_empty());
        let sibling = requests[0].body["id"].as_str().unwrap();
        assert!(
            builder
                .doc_get(&format!("doc.lander.cancel.{sibling}"))
                .await?
                .is_some()
        );
        let key = format!("doc.builder.build.{sibling}");
        let mut doc = builder.doc_get(&key).await?.unwrap();
        doc.value["status"] = json!("stopped");
        builder.doc_update(&key, doc.value, doc.revision).await?;
        answer_gate(
            builder.as_ref(),
            run.fleet.hub("tester").as_ref(),
            Work::NotRun,
            &requests[0],
            sibling,
            &members[4].tree,
        )
        .await?;
        for ask in later {
            assert_eq!(
                run.fleet.ask("coordinator", ask).await?.state,
                Said::Accepted
            );
        }
        let run = run.restarted().await?;
        caught_up(&run).await?;
        assert!(!run.lander.exercise_train("demo").await?);
        assert!(stated(&run.hub, REFUSED).is_empty());
        // The step `compile` failed, but #35 is at fault and not #36 with its crate.
        for (probe, work) in [(1, Work::BuildFails), (0, PASS)] {
            assert!(!run.lander.exercise_train("demo").await?);
            assert!(stated(&run.hub, REFUSED).is_empty());
            let [job] = &answer_probe(&run, &members[probe], work).await?[..] else {
                panic!("one job");
            };
            assert_eq!(job.body["platform"], failed.body["platform"]);
            assert!(!run.lander.exercise_train("demo").await?);
        }
        let refusals = stated(&run.hub, REFUSED);
        assert_eq!(refusals.len(), 1);
        assert_eq!(refusals[0].body["request"], "land-35");
        assert_eq!(refusals[0].body["failure"], "build_failed");
        let line = refusals[0].body["line"].as_str().unwrap();
        assert!(line.contains("step compile"), "{line}");
        assert_eq!(
            refusals[0].env.about.as_ref().unwrap().head.as_ref(),
            Some(&members[1].head)
        );
        let run = run.restarted().await?;
        caught_up(&run).await?;
        let (rest, _) = run.lander.preview_train_gate("demo").await?;
        assert_eq!(
            rest.iter().map(|m| m.pr).collect::<Vec<_>>(),
            [34, 36, 37, 38, 39]
        );
        pass_tip(&run, &rest[3]).await?;
        assert!(run.lander.exercise_train("demo").await?);
        assert_eq!(landings(&run.hub), [34, 36, 37, 38]);
        assert_eq!(run.fleet.asks().await?[0]["pr"], 39);
        assert_eq!(stated(&run.hub, GATE).len(), 6);
        assert_eq!(stated(&run.hub, REFUSED).len(), 1);
        assert_eq!(attempts(&run.fleet.rig.primary).len(), 1);
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn ambiguous_failure_halves_across_restarts_without_pushing_a_probe() -> Result<()> {
        let (run, _) = repository(&["src/a", "src/b", "src/c", "src/d", "src/e"], 5).await?;
        let (all, _) = run.lander.preview_train_gate("demo").await?;
        answer_tip(&run, &all[4], Work::BuildFails).await?;
        assert!(!run.lander.exercise_train("demo").await?);
        let run = run.restarted().await?;
        caught_up(&run).await?;
        assert!(!run.lander.exercise_train("demo").await?);
        assert_eq!(stated(&run.hub, GATE).len(), 3);
        answer_probe(&run, &all[1], Work::TestsFail).await?;
        let verdicts = stated(&run.hub, "evt.tester.verdict");
        assert!(!run.lander.exercise_train("demo").await?);
        let run = run.restarted().await?;
        caught_up(&run).await?;
        assert!(!run.lander.exercise_train("demo").await?);
        assert_eq!(stated(&run.hub, GATE).len(), 4);
        assert!(stated(&run.hub, REFUSED).is_empty());
        answer_probe(&run, &all[0], PASS).await?;
        let run = run.restarted().await?;
        caught_up(&run).await?;
        assert!(!run.lander.exercise_train("demo").await?);
        assert_eq!(run.fleet.on(MAIN).await?, all[0].main);
        assert!(attempts(&run.fleet.rig.primary).is_empty());
        let refusals = stated(&run.hub, REFUSED);
        assert_eq!(refusals.len(), 1);
        assert_eq!(refusals[0].body["request"], "land-35");
        let line = refusals[0].body["line"].as_str().unwrap();
        assert!(
            verdicts
                .iter()
                .any(|m| line.contains(m.body["id"].as_str().unwrap()))
        );
        let (rest, _) = run.lander.preview_train_gate("demo").await?;
        pass_tip(&run, &rest[3]).await?;
        assert!(run.lander.exercise_train("demo").await?);
        assert_eq!(landings(&run.hub), [34, 36, 37, 38]);
        assert_eq!(stated(&run.hub, GATE).len(), 6);
        assert_eq!(attempts(&run.fleet.rig.primary).len(), 1);
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_manual_main_move_waits_even_for_the_old_tests_then_regates_once() -> Result<()> {
        let (run, _) = repository(&["src/a", "src/b"], 2).await?;
        let (first, _) = run.lander.preview_train_gate("demo").await?;
        let ws = &run.fleet.rig.primary;
        let main = with_text(ws, &first[0].main, "manual", "hand\n").await?;
        ws.run_checked(&["update-ref", MAIN, &main], None, None)
            .await?;
        let old = &first[1];
        // Crash after admission but before recording the replies. The
        // pre-send record must still keep the original gate in charge.
        super::super::queue_renew::edit(&run.fleet, |raw| {
            assert_eq!(raw["train_jobs"].as_object().unwrap().len(), 2);
            raw.as_object_mut()
                .unwrap()
                .remove("train_answers")
                .unwrap();
        })
        .await?;
        let run = run.restarted().await?;
        caught_up(&run).await?;
        let (rebased, pass) = run.lander.preview_train_gate("demo").await?;
        assert!(!pass);
        assert_eq!(rebased[0].main, main);
        assert_ne!(rebased[1].merge, old.merge);
        assert_eq!(stated(&run.hub, GATE).len(), 2);
        assert!(
            row(&told(&run.hub, 34).pop().unwrap(), 5)
                .1
                .contains(&old.merge)
        );
        assert_eq!(stack::kept(&run).await?, std::slice::from_ref(&old.merge));
        let builder = run.fleet.hub("builder");
        let tester = run.fleet.hub("tester");
        // Both builds have finished. Neither tester has published yet.
        for m in stated(&run.hub, GATE) {
            let id = m.body["id"].as_str().unwrap();
            answer_gate(
                builder.as_ref(),
                tester.as_ref(),
                Work::Lost("repository", true),
                &m,
                id,
                &old.tree,
            )
            .await?;
        }
        caught_up(&run).await?;
        assert!(!run.lander.exercise_train("demo").await?);
        assert_eq!(stated(&run.hub, GATE).len(), 2);
        assert!(
            run.fleet
                .hub("lander")
                .doc_keys("doc.lander.cancel.")
                .await?
                .is_empty()
        );
        pass_tip(&run, old).await?;
        // A coordinator retry continues to belong to this job. An
        // operator's rerun with the same request does not.
        let request = &stated(&run.hub, GATE)[0];
        let automatic = "20261218-010000-000003";
        let key = format!("doc.builder.build.{automatic}");
        for (id, retry) in [(automatic, true), ("20261218-010000-000004", false)] {
            let body = json!({"id":id,"repo":"demo","head":old.merge,"purpose":"gate",
                "status":"running","automatic_retry":retry,"asked":{"request":request.to_json()}});
            builder
                .doc_create(&format!("doc.builder.build.{id}"), body)
                .await?;
        }
        assert!(!run.lander.exercise_train("demo").await?);
        assert_eq!(stated(&run.hub, GATE).len(), 2);
        let mut doc = builder.doc_get(&key).await?.unwrap();
        doc.value["status"] = json!("not-run");
        builder.doc_update(&key, doc.value, doc.revision).await?;
        let (again, pass) = run.lander.preview_train_gate("demo").await?;
        assert!(!pass);
        assert_eq!(again, rebased);
        let requests = stated(&run.hub, GATE);
        assert_eq!(requests.len(), 4);
        for m in &requests[2..] {
            assert_eq!(m.body["base"], main);
            assert_eq!(m.body["head"], rebased[1].merge);
        }
        let run = run.restarted().await?;
        caught_up(&run).await?;
        pass_tip(&run, &rebased[1]).await?;
        assert!(run.lander.exercise_train("demo").await?);
        assert_eq!(run.fleet.on(MAIN).await?, rebased[1].merge);
        assert_eq!(attempts(&run.fleet.rig.primary).len(), 1);
        assert_eq!(stated(&run.hub, GATE).len(), 4);
        assert!(!run.lander.exercise_train("demo").await?);
        assert!(stack::kept(&run).await?.is_empty());
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn withdrawing_the_routing_pr_waits_for_both_stops_before_restacking() -> Result<()> {
        let (run, later) = repository(&["src/a", "src/b", "src/c", "src/d"], 3).await?;
        let (first, _) = run.lander.preview_train_gate("demo").await?;
        let old = stated(&run.hub, GATE);
        for ask in later {
            assert_eq!(
                run.fleet.ask("coordinator", ask).await?.state,
                Said::Accepted
            );
        }
        stack::leaves(&run, 36).await?;
        let run = run.restarted().await?;
        caught_up(&run).await?;
        let (survivors, pass) = run.lander.preview_train_gate("demo").await?;
        assert!(!pass);
        assert_eq!(&survivors[..2], &first[..2]);
        assert_eq!(survivors[2].pr, 37);
        assert_eq!(stated(&run.hub, GATE).len(), 2);
        let builder = run.fleet.hub("builder");
        for (i, request) in old.iter().enumerate() {
            let id = request.body["id"].as_str().unwrap();
            let stop = builder
                .doc_get(&format!("doc.lander.cancel.{id}"))
                .await?
                .unwrap();
            assert_eq!(
                stop.value["reason"],
                format!("ended: replaced by {}", first[1].merge)
            );
            let key = format!("doc.builder.build.{id}");
            let mut doc = builder.doc_get(&key).await?.unwrap();
            doc.value["status"] = json!("stopped");
            builder.doc_update(&key, doc.value, doc.revision).await?;
            if i == 0 {
                assert!(!run.lander.exercise_train("demo").await?);
                assert_eq!(stated(&run.hub, GATE).len(), 2);
            }
        }
        let run = run.restarted().await?;
        caught_up(&run).await?;
        assert!(!run.lander.exercise_train("demo").await?);
        let requests = stated(&run.hub, GATE);
        assert_eq!(requests.len(), 4);
        assert!(
            requests[2..]
                .iter()
                .all(|m| m.body["head"] == first[1].merge)
        );
        pass_tip(&run, &first[1]).await?;
        assert!(run.lander.exercise_train("demo").await?);
        assert_eq!(landings(&run.hub), [34, 35]);
        assert_eq!(run.fleet.asks().await?[0]["pr"], 37);
        assert_eq!(attempts(&run.fleet.rig.primary).len(), 1);
        run.running.stop().await?;
        Ok(())
    }

    /// Its gate ran on the merge, and a scoped single proves work on the head. So it
    /// keeps v1 where v9 is not written, whatever `write_scoped` says.
    #[tokio::test]
    async fn only_one_ready_member_uses_the_single_landing_contract() -> Result<()> {
        for lines in [
            "",
            "write_scoped=true",
            "write_v9_repositories=['demo']",
            "write_scoped=true\nwrite_v9_repositories=['other']",
        ] {
            let (run, _) = repository(&["src/a"], 1).await?;
            run.fleet.lander(lines)?;
            let (members, _) = run.lander.preview_train_gate("demo").await?;
            pass_tip(&run, &members[0]).await?;
            assert!(run.lander.exercise_train("demo").await?);
            assert_eq!(landings(&run.hub), [34]);
            let sent = attempts(&run.fleet.rig.primary);
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["v"], 1);
            assert!(sent[0]["land"].get("issue").is_none());
            assert!(
                stated(&run.hub, LANDED)[0]
                    .body
                    .get("train_remaining")
                    .is_none()
            );
            assert_eq!(sent[0]["land"]["head"], members[0].head);
            assert_eq!(run.fleet.on(MAIN).await?, members[0].merge);
            run.running.stop().await?;
        }
        Ok(())
    }

    async fn passed_one() -> Result<(Run, Vec<Staged>)> {
        let (run, _) = repository(&["src/a"], 1).await?;
        run.fleet.scoped_one()?;
        let (members, _) = run.lander.preview_train_gate("demo").await?;
        assert_eq!(members.len(), 1);
        pass_tip(&run, &members[0]).await?;
        Ok((run, members))
    }

    /// The receiver refuses v9 by such rules, so every further try would fail.
    #[tokio::test]
    async fn a_listed_repository_keeps_v1_once_its_rules_withdraw_the_full_gate() -> Result<()> {
        for (proof, version) in [("compile", 1), ("full", 9)] {
            let (run, members) = passed_one().await?;
            let rules = run.fleet.hub("rules");
            let mut doc = rules.doc_get("doc.rules.rules").await?.unwrap();
            doc.value["lander"]["group_proof"] = json!({"Demo":proof});
            rules
                .doc_update("doc.rules.rules", doc.value, doc.revision)
                .await?;
            assert!(run.lander.exercise_train("demo").await?);
            let sent = attempts(&run.fleet.rig.primary);
            assert_eq!(sent[0]["v"], version);
            assert_eq!(run.fleet.on(MAIN).await?, members[0].merge);
            landed_one(&run, &members[0]);
            run.running.stop().await?;
        }
        Ok(())
    }

    /// The one event of a repository train of one, and its one push.
    fn landed_one(run: &Run, member: &Staged) {
        assert_eq!(attempts(&run.fleet.rig.primary).len(), 1);
        let events = stated(&run.hub, LANDED);
        let [event] = &events[..] else {
            panic!("not one event: {events:?}");
        };
        assert_eq!(event.env.about.as_ref().unwrap().pr, Some(member.pr));
        assert!(event.body.get("train_remaining").is_none());
        assert_eq!(
            event.body["merge"],
            json!({
                "previous_main":member.main,
                "merge_commit":member.merge,
                "resulting_main":member.merge
            })
        );
    }

    /// Cut before its event, it settles after a restart from the saved mark.
    #[tokio::test]
    async fn a_scoped_repository_train_of_one_names_its_task_and_lands_once() -> Result<()> {
        for cut in [false, true] {
            let (run, members) = passed_one().await?;
            let member = &members[0];
            if cut {
                run.hub.cut(LANDED, 0);
                assert!(run.lander.exercise_train("demo").await.is_err());
                assert!(landings(&run.hub).is_empty());
            } else {
                assert!(run.lander.exercise_train("demo").await?);
            }
            assert_eq!(run.fleet.on(MAIN).await?, member.merge);
            let sent = attempts(&run.fleet.rig.primary);
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0]["v"], 9);
            let land = &sent[0]["land"];
            assert_eq!(land["mode"], "repository");
            assert_eq!(land["repo"], "demo");
            assert!(land.get("gate").is_none());
            assert_eq!(
                (&land["base"], &land["tip"]),
                (&json!(member.main), &json!(member.merge))
            );
            assert_eq!(land["tree"], member.tree);
            let [named] = &land["members"].as_array().unwrap()[..] else {
                panic!("not one member: {land}");
            };
            assert_eq!((&named["pr"], &named["issue"]), (&json!(34), &json!(12)));
            assert_eq!(named["head"], member.head);
            let saved = run.hub.writes().into_iter().filter(|w| w.name == KEY);
            let mut marks = saved.filter_map(|w| {
                let mark = w.value.pointer("/attempt/train/attempt")?;
                Some(mark.clone())
            });
            assert_eq!(marks.next_back().as_ref(), Some(&sent[0]));
            let run = run.restarted().await?;
            caught_up(&run).await?;
            assert!(!run.lander.exercise_train("demo").await?);
            landed_one(&run, member);
            assert_eq!(run.fleet.asks().await?, json!([]));
            run.running.stop().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn renewal_reads_a_repository_train_of_one_from_its_mark() -> Result<()> {
        let (run, members) = passed_one().await?;
        let at = cut_receipt(&run, &members, 9, Value::Null).await?;
        let mut run = run.restarted().await?;
        receipt_repaired(&mut run, &members, at).await?;
        landed_one(&run, &members[0]);
        run.running.stop().await?;
        Ok(())
    }

    /// The operator states the landing where the new primary lacks the mark.
    #[tokio::test]
    async fn a_set_aside_states_a_repository_train_of_one_on_another_primary() -> Result<()> {
        let (run, members) = passed_one().await?;
        run.hub.cut(LANDED, 0);
        assert!(run.lander.exercise_train("demo").await.is_err());
        super::super::queue_renew::edit(&run.fleet, |raw| {
            raw["attempt"]["state"] = json!("Dispatched");
        })
        .await?;
        let receiver = replace_primary(&run, false).await?;
        run.fleet.clock.advance(TTL);
        let mut journal = decide_train(&run, receiver, true).await?;
        journal.finish(&run.fleet.rig.restart().await?).await?;
        landed_one(&run, &members[0]);
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn rewriting_the_shared_build_after_the_save_stops_the_whole_push() -> Result<()> {
        for n in [1, 2] {
            let (run, later) = repository(&["src/a", "docs/b", "src/c"], n).await?;
            let (members, _) = run.lander.preview_train_gate("demo").await?;
            pass_tip(&run, &members[n - 1]).await?;
            let id = stated(&run.hub, GATE)[0].body["id"].clone();
            let key = format!("doc.builder.build.{}", id.as_str().unwrap());
            let builder = run.fleet.hub("builder");
            let old = builder.doc_get(&key).await?.unwrap();
            let why = {
                let dispatch = run.lander.exercise_train("demo");
                tokio::pin!(dispatch);
                tokio::select! {
                    biased;
                    () = run.hub.until(saved) => {
                        builder.doc_update(&key, old.value, old.revision).await?;
                    }
                    early = &mut dispatch => panic!("no saved decision: {early:?}"),
                }
                dispatch.await.unwrap_err().to_string()
            };
            assert!(why.contains("work changed during gate"), "{why}");
            assert_eq!(run.fleet.on(MAIN).await?, members[0].main);
            assert!(landings(&run.hub).is_empty());
            assert!(attempts(&run.fleet.rig.primary).is_empty());
            assert_eq!(run.fleet.asks().await?.as_array().unwrap().len(), n);
            for ask in later {
                assert_eq!(
                    run.fleet.ask("coordinator", ask).await?.state,
                    Said::Accepted
                );
            }
            let run = run.restarted().await?;
            caught_up(&run).await?;
            let (next, passed) = run.lander.preview_train_gate("demo").await?;
            assert!(passed);
            assert_eq!(next.len(), 3);
            assert_eq!(stated(&run.hub, GATE).len(), 2);
            assert!(
                row(&told(&run.hub, 36).pop().unwrap(), 9)
                    .1
                    .starts_with("next train member")
            );
            run.running.stop().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn five_members_have_one_gate_per_platform_and_three_more_wait_through_restart()
    -> Result<()> {
        let files = [
            "native/a",
            "layers.toml",
            "src/c",
            "src/d",
            "docs/e",
            "src/f",
            "src/g",
            "src/h",
        ];
        let (run, later) = repository(&files, 5).await?;
        let (first, pass) = run.lander.preview_train_gate("demo").await?;
        assert!(!pass);
        assert_eq!(first.len(), 5);
        let main = &first[0].main;
        let tip = &first[4];
        let requests = stated(&run.hub, GATE);
        assert_eq!(requests.len(), 2);
        assert_ne!(requests[0].body["platform"], requests[1].body["platform"]);
        for m in &requests {
            let about = m.env.about.as_ref().unwrap();
            assert_eq!((about.pr, about.issue), (Some(38), Some(16)));
            assert_eq!(about.head.as_ref(), Some(&tip.merge));
            assert_eq!(m.body["base"], *main);
            assert_eq!(m.body["head"], tip.merge);
            assert_eq!(m.body["unit"], "repository");
        }
        let kept = run
            .fleet
            .on(&format!("refs/landing/ahead/{}", tip.merge))
            .await?;
        assert_eq!(kept, tip.merge);
        for ask in later {
            assert_eq!(
                run.fleet.ask("coordinator", ask).await?.state,
                Said::Accepted
            );
        }
        let run = run.restarted().await?;
        caught_up(&run).await?;
        let (all, pass) = run.lander.preview_train_gate("demo").await?;
        assert!(!pass);
        assert_eq!(all.len(), 8);
        assert_eq!(&all[..5], first);
        assert!(
            row(&told(&run.hub, 39).pop().unwrap(), 9)
                .1
                .starts_with("next train member 1 of 3")
        );
        assert_eq!(gates(&run.hub).len(), 2);
        pass_tip(&run, tip).await?;
        let (again, pass) = run.lander.preview_train_gate("demo").await?;
        assert!(pass);
        assert_eq!(again, all);
        assert_eq!(gates(&run.hub).len(), 2);
        assert_eq!(run.fleet.on(MAIN).await?, *main);
        assert!(attempts(&run.fleet.rig.primary).is_empty());
        let run = run.restarted().await?;
        caught_up(&run).await?;
        assert!(run.lander.exercise_train("demo").await?);
        assert_eq!(run.fleet.on(MAIN).await?, tip.merge);
        assert_eq!(landings(&run.hub), [34, 35, 36, 37, 38]);
        suffixes(&run, true);
        let sent = attempts(&run.fleet.rig.primary);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["v"], 2);
        let land = &sent[0]["land"];
        assert_eq!(land["base"], *main);
        assert_eq!(land["tip"], tip.merge);
        assert_eq!(land["tree"], tip.tree);
        assert_eq!(land["members"].as_array().unwrap().len(), 5);
        for (i, m) in first.iter().enumerate() {
            let member = &land["members"][i];
            assert_eq!(member["pr"], m.pr);
            assert_eq!(member["head"], m.head);
            assert_eq!(member["merge"], m.merge);
            let event = &stated(&run.hub, LANDED)[i];
            assert_eq!(
                event.body["merge"],
                json!({
                    "previous_main":m.main, "merge_commit":m.merge, "resulting_main":tip.merge
                })
            );
        }
        let bounds = land["evidence"]["hub"].as_array().unwrap();
        let count = |part: &str| {
            bounds
                .iter()
                .filter(|b| b["subject"].as_str().unwrap().contains(part))
                .count()
        };
        assert_eq!(count("evt.roles.receipt"), 1);
        assert_eq!(count("doc_forge.risk."), 5);
        assert_eq!(count("doc_builder.build."), 2);
        assert_eq!(count("doc_tester.run."), 2);
        assert_eq!(gates(&run.hub).len(), 2);
        let run = run.restarted().await?;
        caught_up(&run).await?;
        let (next, pass) = run.lander.preview_train_gate("demo").await?;
        assert!(!pass);
        assert_eq!(next, all[5..]);
        let gates = stated(&run.hub, GATE);
        assert_eq!(gates.len(), 4);
        for request in &gates[2..] {
            assert_eq!(request.body["base"], tip.merge);
            assert_eq!(request.body["head"], next[2].merge);
        }
        // Interrupt publication after the second train has moved both refs.
        pass_tip(&run, &next[2]).await?;
        run.hub.cut(LANDED, 1);
        assert!(run.lander.exercise_train("demo").await.is_err());
        assert_eq!(run.fleet.on(MAIN).await?, next[2].merge);
        assert_eq!(landings(&run.hub), [34, 35, 36, 37, 38, 39]);
        let run = run.restarted().await?;
        caught_up(&run).await?;
        assert!(!run.lander.exercise_train("demo").await?);
        assert_eq!(landings(&run.hub), [34, 35, 36, 37, 38, 39, 40, 41]);
        assert_eq!(stated(&run.hub, GATE).len(), 4);
        assert_eq!(attempts(&run.fleet.rig.primary).len(), 2);
        assert_eq!(run.fleet.asks().await?, json!([]));
        run.running.stop().await?;
        Ok(())
    }

    fn suffixes(run: &Run, requests: bool) {
        let events = stated(&run.hub, LANDED);
        assert!(events.len() > 1);
        let first = &events[0].body["train_remaining"];
        for (i, m) in events.iter().enumerate() {
            if i + 1 == events.len() {
                assert!(m.body.get("train_remaining").is_none());
                continue;
            }
            let group = &m.body["train_remaining"];
            assert_eq!(group["created"], first["created"]);
            assert!(group["created"].is_string());
            assert_eq!(group["after"], first["after"]);
            assert!(group["after"].as_u64().unwrap() < events[0].place.seq);
            let later = group["members"].as_array().unwrap();
            assert_eq!(later.len(), events.len() - i - 1);
            for (row, next) in later.iter().zip(&events[i + 1..]) {
                let about = next.env.about.as_ref().unwrap();
                assert_eq!(row["pr"], about.pr.unwrap());
                assert_eq!(row["issue"], about.issue.unwrap());
                assert_eq!(row["head"], *about.head.as_ref().unwrap());
                assert_eq!(row["merge_commit"], next.body["merge"]["merge_commit"]);
                if requests {
                    assert_eq!(row["request"], format!("land-{}", about.pr.unwrap()));
                } else {
                    assert!(row.get("request").is_none());
                }
            }
        }
    }

    /// Play the result of a whole-train push on the primary. The preview
    /// put the candidate objects there for the gate.
    async fn primary_train(run: &Run, members: &[Staged], pushed: bool) -> Result<Value> {
        let rig = &run.fleet.rig;
        let last = members.last().unwrap();
        let mut mark: Value = serde_json::from_str(include_str!(
            "../../../../contracts/lander/landing-attempt.v2.examples/ok/train.json"
        ))?;
        let evt = run.fleet.hub("lander").stream_state("evt.>").await?;
        for bound in mark["land"]["evidence"]["hub"].as_array_mut().unwrap() {
            if bound["stream"] == "EVT" {
                bound["created"] = json!(evt.created);
                bound["after"] = json!(evt.last);
            }
        }
        mark["receiver"] = json!(rig.receiver);
        mark["land"]["base"] = json!(members[0].main);
        mark["land"]["tip"] = json!(last.merge);
        mark["land"]["tree"] = json!(last.tree);
        mark["land"]["members"] = members
            .iter()
            .map(|m| {
                json!({
                    "pr":m.pr,"head":m.head,"visit":visit_of(&rig.visit,m.pr),
                    "merge":m.merge,"issues":[],"facts":"f".repeat(64)
                })
            })
            .collect();
        if pushed {
            accept_train(run, members, &mark).await?;
        }
        Ok(mark)
    }

    async fn accept_train(run: &Run, members: &[Staged], mark: &Value) -> Result<()> {
        let ws = &run.fleet.rig.primary;
        let previous = run.fleet.on(MARK).await?;
        let last = members.last().unwrap();
        let tree = ws.run_checked(&["mktree"], None, Some(b"")).await?;
        let who = CommitIdentity {
            name: "hgl-ai lander".into(),
            email: "lander@hgl-ai.invalid".into(),
        };
        let next = ws
            .commit_tree(
                tree.trim(),
                &[&previous],
                &format!("lander mark\n\n{mark}\n"),
                &who,
                Time::UNIX_EPOCH,
            )
            .await?;
        let updates = format!(
            "update {MAIN} {} {}\nupdate {MARK} {next} {previous}\n",
            last.merge, members[0].main
        );
        ws.run_checked(&["update-ref", "--stdin"], None, Some(updates.as_bytes()))
            .await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_partial_saved_send_keeps_both_jobs_until_settlement() -> Result<()> {
        use super::super::queue_renew::{done, edit, renewal};
        let (run, _) = repository(&["src/a", "src/b"], 2).await?;
        let (first, _) = run.lander.preview_train_gate("demo").await?;
        let (at, _) = edit(&run.fleet, |raw| {
            let sent = raw["train_sent"]["train_jobs"].as_object_mut().unwrap();
            sent.retain(|_, job| job["platform"] != "linux-x86_64");
            assert_eq!(sent.len(), 1);
        })
        .await?;
        let run = run.restarted().await?;
        done(renewal(&run.fleet, at).await?);
        let doc = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
        for key in ["train_jobs", "train_answers"] {
            assert_eq!(doc[key].as_object().unwrap().len(), 2);
        }
        assert_eq!(doc["train_jobs"], doc["train_sent"]["train_jobs"]);
        let ws = &run.fleet.rig.primary;
        let main = with_text(ws, &first[0].main, "manual", "hand\n").await?;
        ws.run_checked(&["update-ref", MAIN, &main], None, None)
            .await?;
        let builder = run.fleet.hub("builder");
        for platform in ["macos-arm64", "linux-x86_64"] {
            let job = doc["train_jobs"]
                .as_object()
                .unwrap()
                .values()
                .find(|j| j["platform"] == platform)
                .unwrap();
            let key = format!("doc.builder.build.{}", job["build"].as_str().unwrap());
            let mut build = builder.doc_get(&key).await?.unwrap();
            build.value["status"] = json!("stopped");
            builder
                .doc_update(&key, build.value, build.revision)
                .await?;
            caught_up(&run).await?;
            run.lander.preview_train_gate("demo").await?;
            if platform == "macos-arm64" {
                assert_eq!(stated(&run.hub, GATE).len(), 2);
                assert_eq!(
                    stack::kept(&run).await?,
                    std::slice::from_ref(&first[1].merge)
                );
            }
        }
        assert_eq!(stated(&run.hub, GATE).len(), 4);
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn queue_repair_keeps_the_running_gate_apart_from_later_asks() -> Result<()> {
        use super::super::queue_renew::{done, edit, renewal};
        let (run, later) = repository(&["native/a", "src/b", "docs/c"], 2).await?;
        let (first, _) = run.lander.preview_train_gate("demo").await?;
        assert_eq!(first.len(), 2);
        for ask in later {
            assert_eq!(
                run.fleet.ask("coordinator", ask).await?.state,
                Said::Accepted
            );
        }
        let (at, _) = edit(&run.fleet, |raw| {
            raw["train_gate"]["members"][0]["staged"]["merge"] = json!("damaged");
            raw.as_object_mut().unwrap().remove("train_jobs");
            let reply = raw["train_answers"]
                .as_object()
                .unwrap()
                .values()
                .next()
                .unwrap()
                .clone();
            raw["train_answers"]["orphan"] = reply;
        })
        .await?;
        let run = run.restarted().await?;
        done(renewal(&run.fleet, at).await?);
        caught_up(&run).await?;
        let (all, pass) = run.lander.preview_train_gate("demo").await?;
        assert!(!pass);
        assert_eq!(all.len(), 3);
        assert_eq!(&all[..2], first);
        let doc = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
        assert_eq!(doc["train_jobs"].as_object().unwrap().len(), 2);
        assert!(doc["train_answers"]["orphan"].is_null());
        assert_eq!(stated(&run.hub, GATE).len(), 2);
        assert!(
            row(&told(&run.hub, 36).pop().unwrap(), 9)
                .1
                .starts_with("next train member")
        );
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn late_push_cannot_rebind_a_mark_only_train_member() -> Result<()> {
        mark_only_binding(false).await
    }

    #[tokio::test]
    async fn supplement_keeps_a_mark_only_train_binding() -> Result<()> {
        mark_only_binding(true).await
    }

    async fn mark_only_binding(supplement: bool) -> Result<()> {
        use super::super::queue_renew::{done, edit, renewal};
        let (run, _) = repository(&["native/a", "src/b", "docs/c"], 3).await?;
        let (members, _) = run.lander.preview_train_gate("demo").await?;
        let forge = run.fleet.hub("forge");
        for (push, head, task) in [(11, &members[1].head, 14), (10, &members[0].head, 13)] {
            let about = About {
                repo: Some("demo".into()),
                pr: Some(35),
                issue: Some(task),
                head: Some(head.clone()),
                ..Default::default()
            };
            forge
                .publish(
                    Draft::new(
                        "evt.forge.pr",
                        json!({"kind":"pull-request-synchronized","push":push}),
                    )
                    .about(about),
                )
                .await?;
        }
        if supplement {
            forge
                .publish(
                    Draft::new(
                        "evt.forge.pr",
                        json!({"kind":"pull-request-opened","mergeable":true}),
                    )
                    .about(About {
                        repo: Some("demo".into()),
                        pr: Some(35),
                        head: Some(members[1].head.clone()),
                        ..Default::default()
                    }),
                )
                .await?;
        }
        let mark = primary_train(&run, &members, true).await?;
        let (at, _) = edit(&run.fleet, |raw| {
            raw["attempt"] = json!({"nonce":mark["nonce"],"state":"Dispatched"});
        })
        .await?;
        let mut run = run.restarted().await?;
        tokio::select! {
            reply = renewal(&run.fleet, at) => done(reply?),
            _ = run.running.wait(|s| s.deferred.iter().any(|id| id == "renew-1")) => panic!("proved task deferred"),
        }
        let events = stated(&run.hub, LANDED);
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].body["train_remaining"]["members"][0]["issue"], 14);
        assert_eq!(events[1].env.about.as_ref().unwrap().issue, Some(14));
        suffixes(&run, false);
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn renewing_a_lost_train_states_each_merge_in_order_without_a_push() -> Result<()> {
        use super::super::queue_renew::{done, edit, renewal};
        let (run, _) = repository(&["native/a", "src/b", "docs/c"], 3).await?;
        let (members, _) = run.lander.preview_train_gate("demo").await?;
        assert_eq!(members.len(), 3);
        let mark = primary_train(&run, &members, true).await?;
        let tip = &members[2].merge;
        let (at, _) = edit(&run.fleet, |raw| {
            raw["attempt"] =
                json!({"nonce":mark["nonce"],"state":"Dispatched","staged":{"merge":tip}});
        })
        .await?;
        let run = run.restarted().await?;
        done(renewal(&run.fleet, at).await?);
        assert_eq!(run.fleet.asks().await?, json!([]));
        suffixes(&run, false);
        let events = stated(&run.hub, LANDED);
        assert_eq!(events.len(), members.len());
        for (m, event) in members.iter().zip(events) {
            let about = event.env.about.unwrap();
            assert_eq!(about.pr, Some(m.pr));
            assert_eq!(about.head.as_ref(), Some(&m.head));
            assert_eq!(about.issue, Some(m.pr - 22));
            assert_eq!(
                event.body["merge"],
                json!({
                    "previous_main":m.main,"merge_commit":m.merge,"resulting_main":tip
                })
            );
            assert_eq!(event.body["mark"], "rules");
        }
        assert_eq!(run.fleet.on(MAIN).await?, *tip);
        assert!(attempts(&run.fleet.rig.primary).is_empty());
        assert!(stated(&run.hub, REFUSED).is_empty());
        // Forge can name the whole push's tip for an earlier PR. The
        // event with that PR's own merge must stay its only one.
        super::super::follow::told(&run.fleet, "one-push", 34, &members[0].head, tip).await?;
        run.until(|hub| super::super::byhand::passed(hub, tip))
            .await?;
        assert_eq!(landings(&run.hub), [34, 35, 36]);
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn renewal_after_a_lost_row_keeps_the_saved_judgements() -> Result<()> {
        use super::super::queue_renew::{done, edit, renewal};
        let (run, members) = dispatched(true).await?;
        let (at, _) = edit(&run.fleet, |raw| {
            raw["asks"].as_array_mut().unwrap().remove(0);
        })
        .await?;
        let run = run.restarted().await?;
        done(renewal(&run.fleet, at).await?);
        assert_eq!(landings(&run.hub), [34, 35, 36]);
        // The intact decision includes requests and reviews.
        suffixes(&run, true);
        for (m, event) in members.iter().zip(stated(&run.hub, LANDED)) {
            assert_eq!(event.body["review"]["stages"][0]["seq"], m.pr);
            assert_eq!(event.body["review"]["revision"], 31);
        }
        assert!(attempts(&run.fleet.rig.primary).is_empty());
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_null_attempt_with_an_active_row_recovers_the_entire_train() -> Result<()> {
        use super::super::queue_renew::{done, edit, renewal};
        let (run, _) = dispatched(true).await?;
        let (at, _) = edit(&run.fleet, |raw| raw["attempt"] = Value::Null).await?;
        let run = run.restarted().await?;
        done(renewal(&run.fleet, at).await?);
        assert_eq!(landings(&run.hub), [34, 35, 36]);
        assert_eq!(run.fleet.asks().await?, json!([]));
        run.running.stop().await?;
        Ok(())
    }

    /// Restart at a saved dispatch, including when the push reply was lost.
    async fn dispatched(pushed: bool) -> Result<(Run, Vec<Staged>)> {
        let (run, _) = repository(&["native/a", "src/b", "docs/c"], 3).await?;
        dispatch_three(run, pushed).await
    }

    async fn dispatch_three(run: Run, pushed: bool) -> Result<(Run, Vec<Staged>)> {
        use super::super::queue_renew::edit;
        let (members, _) = run.lander.preview_train_gate("demo").await?;
        let previous = run.fleet.on(MARK).await?;
        let mark = primary_train(&run, &members, pushed).await?;
        let review = |pr: u64| {
            let seat = hgl_ai_kit::hub::Seat::Worker {
                role: "review".into(),
                repo: "demo".into(),
                issue: pr - 22,
            }
            .key()
            .unwrap();
            json!({"revision":31,"outcome":{"holds":{
                "rule":"ordinary","path":"one","stages":[{"stage":"first","seq":pr,"seat":seat,
                "family":"gemini","model":"gemini-4-neon","proof":"bridge","carry":"exact"}]
            }}})
        };
        edit(&run.fleet, |raw| {
            let prefix: Vec<_> = members
                .iter()
                .enumerate()
                .take(2)
                .map(|(i, m)| json!({"ask":raw["asks"][i],"staged":m,"review":review(m.pr)}))
                .collect();
            let last = &mut raw["asks"][2];
            last["under_way"] = json!(true);
            last["revision"] = json!(last["revision"].as_u64().unwrap() + 1);
            let platforms = ["linux-x86_64", "macos-arm64"];
            let proofs = platforms.map(|platform| {
                json!({"unit":"repository","platform":platform,
                "build":201,"verdict":202,"records":{"doc.builder.build.20261222-120000-ab0001":870}})
            });
            raw["attempt"] = json!({
                "ask":last,"staged":members[2],"primary":mark["receiver"],"mark":previous,
                "nonce":mark["nonce"],"unit":{"unit":"repository","platforms":platforms},
                "review":review(members[2].pr),"proofs":proofs,"state":"Dispatched",
                "train":{"attempt":mark,"prefix":prefix,"overlaps":[],"remaining":true}
            });
        })
        .await?;
        Ok((run, members))
    }

    #[tokio::test]
    async fn after_a_lost_reply_and_a_cut_between_events_the_same_reviews_finish_once() -> Result<()>
    {
        let (run, members) = dispatched(true).await?;
        let h = run.fleet.hub("lander");
        let remote = run.fleet.rig.restart().await?;
        let mut journal = Journal::acquire(h.clone(), "demo", "restart", TTL).await?;
        let old = run.fleet.on(MARK).await?;
        assert!(journal.recover(&remote).await?.is_some());
        assert_ne!(run.fleet.on(MARK).await?, old);
        run.hub.cut(LANDED, 1);
        assert!(journal.finish(&remote).await.is_err());
        assert_eq!(landings(&run.hub), [34]);
        assert_eq!(journal.queue().asks().len(), 3);
        // A Rules change may reach Coordinator between members (#6040).
        let changed: Value = serde_json::from_str(include_str!(
            "../../../../contracts/rules/evt.rules.changed.v1.examples/ok/repo-cap.json"
        ))?;
        let between = run
            .fleet
            .hub("rules")
            .publish(Draft::new("evt.rules.changed", changed["body"].clone()))
            .await?
            .place
            .seq;
        run.fleet.clock.advance(TTL);
        let mut again = Journal::acquire(h, "demo", "again", TTL).await?;
        again.finish(&run.fleet.rig.restart().await?).await?;
        assert!(again.queue().asks().is_empty());
        assert!(again.recover(&remote).await?.is_none());
        assert_eq!(landings(&run.hub), [34, 35, 36]);
        let events = stated(&run.hub, LANDED);
        assert!(events[0].place.seq < between && between < events[1].place.seq);
        suffixes(&run, true);
        for (m, event) in members.iter().zip(events) {
            assert_eq!(event.body["merge"]["merge_commit"], m.merge);
            assert_eq!(event.body["merge"]["previous_main"], m.main);
            assert_eq!(event.body["merge"]["resulting_main"], members[2].merge);
            assert_eq!(event.body["review"]["revision"], 31);
            assert_eq!(event.body["review"]["stages"][0]["seq"], m.pr);
        }
        assert!(attempts(&run.fleet.rig.primary).is_empty());
        run.running.stop().await?;
        Ok(())
    }

    // Restore the pre-cleanup document after the final event to model the
    // cut between publication and the queue write.
    async fn cut_train(count: usize) -> Result<Run> {
        use super::super::queue_renew::edit;
        let (run, _) = dispatched(true).await?;
        let h = run.fleet.hub("lander");
        let mut journal = Journal::acquire(h.clone(), "demo", "restart", TTL).await?;
        let remote = run.fleet.rig.restart().await?;
        assert!(journal.recover(&remote).await?.is_some());
        if count == 3 {
            let mut before = h.doc_get(KEY).await?.unwrap().value;
            before.as_object_mut().unwrap().remove("_lease");
            journal.finish(&remote).await?;
            edit(&run.fleet, |raw| *raw = before).await?;
        } else {
            run.hub.cut(LANDED, count);
            assert!(journal.finish(&remote).await.is_err());
        }
        assert_eq!(landings(&run.hub), &[34, 35, 36][..count]);
        run.fleet.clock.advance(TTL);
        Ok(run)
    }

    #[tokio::test]
    async fn a_published_suffix_preserves_original_requests_when_the_record_is_lost() -> Result<()>
    {
        use super::super::queue_renew::{done, edit, renewal};
        for count in 1..=3 {
            let run = cut_train(count).await?;
            let (at, _) = edit(&run.fleet, |raw| raw["attempt"] = Value::Null).await?;
            let run = run.restarted().await?;
            done(renewal(&run.fleet, at).await?);
            assert_eq!(landings(&run.hub), [34, 35, 36]);
            suffixes(&run, true);
            assert_eq!(run.fleet.asks().await?, json!([]));
            let doc = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
            for key in [
                "train_gate",
                "train_jobs",
                "train_sent",
                "train_answers",
                "train",
                "fences",
            ] {
                assert!(doc.get(key).is_none(), "{key}");
            }
            assert!(attempts(&run.fleet.rig.primary).is_empty());
            run.running.stop().await?;
        }
        Ok(())
    }

    const RENEWAL_PLAN: &str = "doc.lander.renewal.demo.renew-1.plan";

    fn receipt_of(members: &[Staged]) -> (String, Value) {
        let tip = &members.last().unwrap().merge;
        let rows: Vec<_> = members
            .iter()
            .map(|m| json!({"pr":m.pr,"head":m.head,"merge":m.merge}))
            .collect();
        (
            format!("doc.lander.published.demo.{tip}"),
            json!({"repo":"demo","tip":tip,"members":rows}),
        )
    }

    /// Land the passed train and stop after its events and its membership,
    /// before the receipt. Then lose the attempt and the gate with its jobs.
    async fn cut_receipt(run: &Run, members: &[Staged], version: u64, left: Value) -> Result<u64> {
        let (key, _) = receipt_of(members);
        run.hub.cut(&key, 0);
        assert!(run.lander.exercise_train("demo").await.is_err());
        let sent = attempts(&run.fleet.rig.primary);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["v"], version);
        let prs: Vec<_> = members.iter().map(|m| m.pr).collect();
        assert_eq!(landings(&run.hub), prs);
        let h = run.fleet.hub("lander");
        let overlaps = key.replace(".published.", ".overlaps.");
        assert!(h.doc_get(&overlaps).await?.is_some());
        assert!(h.doc_get(&key).await?.is_none());
        let (at, _) = super::super::queue_renew::edit(&run.fleet, |raw| {
            raw["attempt"] = left;
            let raw = raw.as_object_mut().unwrap();
            for part in ["train_gate", "train_jobs", "train_sent", "train_answers"] {
                raw.remove(part);
            }
            let last = raw["asks"].as_array().unwrap().last().unwrap();
            assert_eq!(last["pr"], members.last().unwrap().pr);
            assert_eq!(last["under_way"], true);
        })
        .await?;
        Ok(at)
    }

    /// The renewal fails at the receipt, then after it, and goes on. It states
    /// no landing again and keeps the readable ask waiting at a new revision.
    async fn receipt_repaired(run: &mut Run, members: &[Staged], at: u64) -> Result<()> {
        use super::super::queue_renew::{answered, done};
        let (key, expected) = receipt_of(members);
        let h = run.fleet.hub("lander");
        let raw = h.doc_get(KEY).await?.unwrap().value;
        let request = format!("land-{}", members.last().unwrap().pr);
        let mut waiting = raw["asks"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(waiting["request"], request);
        assert!(raw["accepted"][&request].is_object());
        assert_eq!(raw.get("dropping"), Some(&Value::Null));
        waiting["revision"] = json!(waiting["revision"].as_u64().unwrap() + 1);
        waiting.as_object_mut().unwrap().remove("under_way");
        let before = stated(&run.hub, LANDED);
        run.hub.cut(&key, 0);
        run.hub.cut(RENEWAL_PLAN, 0);
        let (reply, tries) = answered(&run.fleet, &mut run.running, at).await?;
        done(reply);
        assert_eq!(tries, 2);
        let doc = h.doc_get(&key).await?.unwrap();
        assert_eq!(doc.value, expected);
        let writes = run.hub.writes();
        assert_eq!(writes.iter().filter(|w| w.name == key).count(), 1);
        assert_eq!(stated(&run.hub, LANDED), before);
        assert!(stated(&run.hub, REFUSED).is_empty());
        let saved = h.doc_get(KEY).await?.unwrap().value;
        assert!(saved["asks"].as_array().unwrap().contains(&waiting));
        Ok(())
    }

    async fn passed_pair() -> Result<(Run, Vec<Staged>)> {
        let (run, _) = repository(&["src/a", "src/b"], 2).await?;
        let (members, _) = run.lander.preview_train_gate("demo").await?;
        assert_eq!(members.len(), 2);
        pass_tip(&run, &members[1]).await?;
        Ok((run, members))
    }

    #[tokio::test]
    async fn renewal_repairs_the_receipt_that_a_late_report_needs() -> Result<()> {
        let other = json!({"nonce":hgl_ai_kit::hub::new_id(),"state":"Dispatched"});
        // Nothing is left of the attempt, or what is left names another one.
        for left in [Value::Null, other] {
            let (run, members) = passed_pair().await?;
            let at = cut_receipt(&run, &members, 2, left).await?;
            let mut run = run.restarted().await?;
            receipt_repaired(&mut run, &members, at).await?;

            let first = stated(&run.hub, LANDED)[0].place.clone();
            run.hub.remove(&first);
            replace_primary(&run, false).await?;
            let run = run.restarted().await?;
            let tip = &members[1].merge;
            super::super::follow::told(&run.fleet, "one-push", 34, &members[0].head, tip).await?;
            run.until(|hub| super::super::byhand::passed(hub, tip))
                .await?;
            assert_eq!(landings(&run.hub), [35]);
            run.running.stop().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn renewal_reads_a_scoped_repository_train_from_its_mark() -> Result<()> {
        let (run, members) = passed_pair().await?;
        run.fleet.scoped()?;
        let at = cut_receipt(&run, &members, 7, Value::Null).await?;
        let land = &attempts(&run.fleet.rig.primary)[0]["land"];
        assert_eq!(land["mode"], "repository");
        assert_eq!(land["repo"], "demo");
        let tasks: Vec<_> = land["members"].as_array().unwrap().iter().collect();
        assert_eq!(
            (&tasks[0]["issue"], &tasks[1]["issue"]),
            (&json!(12), &json!(13))
        );
        let mut run = run.restarted().await?;
        receipt_repaired(&mut run, &members, at).await?;
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn renewal_refuses_another_receipt_for_the_same_tip() -> Result<()> {
        use super::super::queue_renew::renewal;
        let (run, members) = passed_pair().await?;
        let at = cut_receipt(&run, &members, 2, Value::Null).await?;
        let (key, mut other) = receipt_of(&members);
        other["members"].as_array_mut().unwrap().remove(0);
        let h = run.fleet.hub("lander");
        h.doc_create(&key, other.clone()).await?;
        let mut run = run.restarted().await?;
        tokio::select! {
            reply = renewal(&run.fleet, at) => panic!("conflicting receipt accepted: {reply:?}"),
            _ = run.running.wait(|s| s.deferred.iter().any(|id| id == "renew-1")) => {}
        }
        assert_eq!(h.doc_get(&key).await?.unwrap().value, other);
        assert!(h.doc_get(RENEWAL_PLAN).await?.is_none());
        let raw = h.doc_get(KEY).await?.unwrap().value;
        assert_eq!(raw["asks"][1]["under_way"], true);
        assert_eq!(landings(&run.hub), [34, 35]);
        assert!(stated(&run.hub, REFUSED).is_empty());
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_corrupt_prefix_request_cannot_change_the_suffix_or_cost_reviews() -> Result<()> {
        use super::super::queue_renew::{done, edit, renewal};
        for (count, lost_acceptance) in [(0, false), (1, false), (1, true)] {
            let run = cut_train(count).await?;
            let (at, _) = edit(&run.fleet, |raw| {
                raw["attempt"]["train"]["prefix"][1]["ask"]["request"] = json!("land-other");
                if lost_acceptance {
                    raw["accepted"]
                        .as_object_mut()
                        .unwrap()
                        .remove("land-35")
                        .unwrap();
                }
            })
            .await?;
            let run = run.restarted().await?;
            done(renewal(&run.fleet, at).await?);
            assert_eq!(landings(&run.hub), [34, 35, 36]);
            suffixes(&run, true);
            for event in stated(&run.hub, LANDED) {
                assert_eq!(event.body["review"]["revision"], 31);
            }
            run.running.stop().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn landed_replay_rechecks_the_accepted_visit_bound() -> Result<()> {
        use super::super::queue_renew::edit;
        let run = cut_train(0).await?;
        edit(&run.fleet, lower_bound).await?;
        let mut journal = Journal::acquire(run.fleet.hub("lander"), "demo", "again", TTL).await?;
        let err = journal
            .finish(&run.fleet.rig.restart().await?)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("accepted mark differs"), "{err:#}");
        assert!(landings(&run.hub).is_empty());
        run.running.stop().await?;
        Ok(())
    }

    fn lower_bound(raw: &mut Value) {
        let evidence = &mut raw["attempt"]["train"]["attempt"]["land"]["evidence"];
        let bound = evidence["hub"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|row| row["subject"] == "evt.forge.pr")
            .unwrap();
        bound["after"] = json!(bound["after"].as_u64().unwrap() - 1);
    }

    async fn replace_primary(run: &Run, inherit: bool) -> Result<String> {
        if !inherit {
            run.fleet
                .rig
                .primary
                .run_checked(&["update-ref", "-d", MARK], None, None)
                .await?;
        }
        super::super::renew::renew(&run.fleet)
    }

    async fn on_replacement(inherit: bool) -> Result<(Run, Journal)> {
        let (run, _) = dispatched(true).await?;
        let receiver = replace_primary(&run, inherit).await?;
        let journal = decide_train(&run, receiver, true).await?;
        Ok((run, journal))
    }

    #[tokio::test]
    async fn first_aside_rejects_a_changed_cutoff_before_fencing() -> Result<()> {
        let run = cut_train(0).await?;
        super::super::queue_renew::edit(&run.fleet, lower_bound).await?;
        let before = run.fleet.on(MARK).await?;
        let result = decide_train(&run, run.fleet.rig.receiver.clone(), true).await;
        assert_eq!(run.fleet.on(MARK).await?, before);
        assert!(result.is_err());
        assert!(landings(&run.hub).is_empty());
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn stripped_aside_cannot_reconfirm_a_changed_cutoff() -> Result<()> {
        let (run, journal) = on_replacement(false).await?;
        journal.release().await?;
        super::super::queue_renew::edit(&run.fleet, strip_aside).await?;
        let before = run.fleet.on(MARK).await?;
        let err = Journal::acquire(run.fleet.hub("lander"), "demo", "again", TTL)
            .await
            .err()
            .expect("missing confirmation after receiver change");
        assert!(err.to_string().contains("invalid saved train"), "{err:#}");
        assert_eq!(run.fleet.on(MARK).await?, before);
        assert!(landings(&run.hub).is_empty());
        run.running.stop().await?;
        Ok(())
    }

    fn strip_aside(raw: &mut Value) {
        lower_bound(raw);
        raw["attempt"]["train"]
            .as_object_mut()
            .unwrap()
            .remove("aside")
            .unwrap();
    }

    #[tokio::test]
    async fn same_receiver_cannot_ignore_an_archived_confirmation() -> Result<()> {
        let (run, _) = dispatched(true).await?;
        let receiver = &run.fleet.rig.receiver;
        let journal = decide_train(&run, receiver.clone(), true).await?;
        journal.release().await?;
        let h = run.fleet.hub("lander");
        let mut doc = h.doc_get(KEY).await?.unwrap();
        let drop = doc.value["drops"].as_array_mut().unwrap().pop().unwrap();
        h.doc_create("doc.lander.dropped.demo.aside", drop).await?;
        strip_aside(&mut doc.value);
        h.doc_update(KEY, doc.value, doc.revision).await?;
        let before = run.fleet.on(MARK).await?;
        let mut again = Journal::acquire(h, "demo", "again", TTL).await?;
        let err = set_train_aside(&run, &mut again, "second", receiver, receiver, true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("prior train set-aside"), "{err:#}");
        assert!(again.finish(&run.fleet.rig.restart().await?).await.is_err());
        assert_eq!(run.fleet.on(MARK).await?, before);
        assert!(landings(&run.hub).is_empty());
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn replacement_recognises_a_member_at_the_common_tip() -> Result<()> {
        late_merge(false, false).await
    }

    #[tokio::test]
    async fn replacement_recognises_a_member_after_a_later_dispatch() -> Result<()> {
        late_merge(true, false).await
    }

    #[tokio::test]
    async fn replacement_recognises_a_member_after_its_landing_expires() -> Result<()> {
        late_merge(true, true).await
    }

    async fn late_merge(later: bool, expired: bool) -> Result<()> {
        let (run, asks) = repository(&["native/a", "src/b", "docs/c", "src/d"], 3).await?;
        let (run, _) = dispatch_three(run, true).await?;
        let receiver = replace_primary(&run, false).await?;
        let mut journal = decide_train(&run, receiver, true).await?;
        journal.finish(&run.fleet.rig.restart().await?).await?;
        assert_eq!(landings(&run.hub), [34, 35, 36]);
        journal.release().await?;
        let run = run.restarted().await?;
        let mut expected = vec![34, 35, 36];
        if later {
            dispatch_later(&run, asks, 37).await?;
            expected.push(37);
        }
        let first = &stated(&run.hub, LANDED)[0];
        let head = first.env.about.as_ref().unwrap().head.as_deref().unwrap();
        let tip = first.body["merge"]["resulting_main"].as_str().unwrap();
        if expired {
            run.hub.remove(&first.place);
            expected.remove(0);
            assert_eq!(landings(&run.hub), expected);
        }
        super::super::follow::told(&run.fleet, "one-push", 34, head, tip).await?;
        run.until(|hub| super::super::byhand::passed(hub, tip))
            .await?;
        assert_eq!(landings(&run.hub), expected);
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn replacement_aside_binds_the_original_visit_bound() -> Result<()> {
        let (run, journal) = on_replacement(false).await?;
        drop(journal);
        run.fleet.clock.advance(TTL);
        super::super::queue_renew::edit(&run.fleet, lower_bound).await?;
        let mut again = Journal::acquire(run.fleet.hub("lander"), "demo", "again", TTL).await?;
        let remote = run.fleet.rig.restart().await?;
        let err = again.finish(&remote).await.unwrap_err();
        assert!(err.to_string().contains("set-aside"), "{err:#}");
        assert!(landings(&run.hub).is_empty());

        let receiver = remote.identity().await?;
        let fence = run.fleet.on(MARK).await?;
        let second = set_train_aside(&run, &mut again, "second", &receiver, &receiver, true).await;
        let finish = again.finish(&remote).await;
        assert_eq!(landings(&run.hub), Vec::<u64>::new());
        assert_eq!(run.fleet.on(MARK).await?, fence);
        for err in [second.unwrap_err(), finish.unwrap_err()] {
            assert!(err.to_string().contains("set-aside"), "{err:#}");
        }
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn replacement_aside_accepts_the_same_decision_on_a_new_primary() -> Result<()> {
        let (run, mut journal) = on_replacement(false).await?;
        let remote = run.fleet.rig.restart().await?;
        let was = remote.identity().await?;
        let receiver = replace_primary(&run, false).await?;
        set_train_aside(&run, &mut journal, "second", &was, &receiver, true).await?;
        journal.finish(&remote).await?;
        assert_eq!(landings(&run.hub), [34, 35, 36]);
        suffixes(&run, true);
        assert!(journal.queue().asks().is_empty());
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn replacement_aside_repairs_a_lost_row_with_only_a_fence() -> Result<()> {
        repair_aside(false, false).await
    }

    #[tokio::test]
    async fn replacement_aside_repairs_a_lost_row_with_an_inherited_mark() -> Result<()> {
        repair_aside(true, false).await
    }

    #[tokio::test]
    async fn replacement_aside_repairs_a_lost_attempt_with_only_a_fence() -> Result<()> {
        repair_aside(false, true).await
    }

    #[tokio::test]
    async fn replacement_aside_repairs_a_lost_attempt_with_an_inherited_mark() -> Result<()> {
        repair_aside(true, true).await
    }

    async fn aside_after_first(inherit: bool) -> Result<Run> {
        let (run, journal) = on_replacement(inherit).await?;
        cut_aside(run, journal, 1).await
    }

    async fn cut_aside(run: Run, mut journal: Journal, count: usize) -> Result<Run> {
        run.hub.cut(LANDED, count);
        assert!(
            journal
                .finish(&run.fleet.rig.restart().await?)
                .await
                .is_err()
        );
        assert_eq!(landings(&run.hub), &[34][..count]);
        drop(journal);
        run.fleet.clock.advance(TTL);
        Ok(run)
    }

    #[tokio::test]
    async fn a_damaged_confirmation_cannot_discard_the_suffix() -> Result<()> {
        let run = aside_after_first(false).await?;
        deferred_aside(run, |raw| {
            lower_bound(raw);
            raw["drops"][0]["confirmed"] = raw["attempt"].take();
        })
        .await
    }

    #[tokio::test]
    async fn skip_merge_cannot_restate_a_pending_train_at_its_tip() -> Result<()> {
        pending_merge(false).await?;
        pending_merge(true).await
    }

    async fn pending_merge(drop_only: bool) -> Result<()> {
        use super::super::{follow, queue_renew, renew, skip};
        let run = aside_after_first(false).await?;
        queue_renew::edit(&run.fleet, |raw| {
            raw["attempt"] = Value::Null;
            if drop_only {
                raw["train_gate"] = Value::Null;
                raw["train_sent"] = Value::Null;
            } else {
                raw["drops"] = Value::Null;
            }
        })
        .await?;
        let first = &stated(&run.hub, LANDED)[0];
        let head = first.env.about.as_ref().unwrap().head.as_deref().unwrap();
        let tip = first.body["merge"]["resulting_main"].as_str().unwrap();
        follow::told(&run.fleet, "one-push", 34, head, tip).await?;
        let run = run.restarted().await?;
        let why = tokio::select! {
            reply = skip::skip(&run.fleet, "skip-1", 34, "one-push") => renew::refusal(reply?),
            ended = run.lander.merges() => panic!("{ended:?}"),
        };
        assert_eq!(landings(&run.hub), [34]);
        assert!(why.contains("set that attempt aside"), "{why}");
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn lost_drops_cannot_discard_a_published_suffix() -> Result<()> {
        let run = aside_after_first(false).await?;
        // Even if a replacement lost the tip as well, EVT proves that
        // this train had already started publishing.
        let first = &stated(&run.hub, LANDED)[0];
        let base = first.body["merge"]["previous_main"].as_str().unwrap();
        super::super::follow::moved(&run.fleet, base).await?;
        deferred_aside(run, |raw| {
            raw["attempt"] = Value::Null;
            raw["drops"] = json!("corrupt");
        })
        .await
    }

    #[tokio::test]
    async fn lost_drops_cannot_discard_the_push_before_publication() -> Result<()> {
        let (run, journal) = on_replacement(false).await?;
        let run = cut_aside(run, journal, 0).await?;
        deferred_aside(run, |raw| {
            raw["attempt"] = Value::Null;
            raw["drops"][0]["by"] = Value::Null;
        })
        .await
    }

    async fn deferred_aside(run: Run, change: impl FnOnce(&mut Value)) -> Result<()> {
        use super::super::queue_renew::{edit, renewal};
        let before = landings(&run.hub);
        let (at, _) = edit(&run.fleet, change).await?;
        let mut run = run.restarted().await?;
        tokio::select! {
            reply = renewal(&run.fleet, at) => panic!("damaged confirmation accepted: {reply:?}"),
            _ = run.running.wait(|s| s.deferred.iter().any(|id| id == "renew-1")) => {}
        }
        assert_eq!(landings(&run.hub), before);
        let raw = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
        assert_eq!(raw["asks"][2]["under_way"], true);
        assert!(raw["train_gate"].is_object());
        run.running.stop().await?;
        Ok(())
    }

    async fn repair_aside(inherit: bool, lose_attempt: bool) -> Result<()> {
        let run = aside_after_first(inherit).await?;
        repaired_aside(run, |raw| {
            if lose_attempt {
                raw["attempt"] = Value::Null;
            } else {
                raw["asks"].as_array_mut().unwrap().remove(1);
            }
        })
        .await
    }

    #[tokio::test]
    async fn repeated_confirmations_repair_the_same_train() -> Result<()> {
        let run = reconfirmed(1, false).await?;
        repaired_aside(run, |raw| raw["attempt"] = Value::Null).await
    }

    async fn reconfirmed(count: usize, replace: bool) -> Result<Run> {
        let (run, mut journal) = on_replacement(false).await?;
        let was = run.fleet.rig.restart().await?.identity().await?;
        let receiver = if replace {
            replace_primary(&run, false).await?
        } else {
            was.clone()
        };
        set_train_aside(&run, &mut journal, "second", &was, &receiver, true).await?;
        cut_aside(run, journal, count).await
    }

    #[tokio::test]
    async fn two_confirmations_cannot_disagree_about_the_visit_bound() -> Result<()> {
        conflicting_bounds(false).await?;
        conflicting_bounds(true).await
    }

    async fn conflicting_bounds(replace: bool) -> Result<()> {
        use hgl_ai_lander::journal::Record;
        use sha2::{Digest, Sha256};
        let run = reconfirmed(0, replace).await?;
        deferred_aside(run, |raw| {
            // Each copy agrees with its own answer. Only comparison
            // with the earlier confirmation exposes the changed bound.
            lower_bound(raw);
            let copy = raw["attempt"].take();
            let record: Record = serde_json::from_value(copy.clone()).unwrap();
            let digest = Sha256::digest(serde_json::to_vec(&record).unwrap());
            raw["drops"][0]["confirmed"] = copy;
            raw["drops"][0]["aside"]["decision"] = json!(format!("{digest:x}"));
        })
        .await
    }

    #[tokio::test]
    async fn renewal_keeps_the_previous_confirmation_for_the_next_receiver() -> Result<()> {
        use super::super::queue_renew::edit;
        for split in [
            None,
            Some(("confirmed", "aside")),
            Some(("aside", "confirmed")),
        ] {
            let run = aside_after_first(false).await?;
            let was = run.fleet.rig.restart().await?.identity().await?;
            let third = replace_primary(&run, false).await?;
            let hub = run.fleet.hub("lander");
            let original = hub.doc_get(KEY).await?.unwrap().value;
            if let Some((missing, _)) = split {
                let mut archive = original["drops"][0].clone();
                archive.as_object_mut().unwrap().remove(missing);
                hub.doc_create("doc.lander.dropped.demo.aside", archive)
                    .await?;
            }
            let (at, before) = edit(&run.fleet, |raw| {
                raw["fences"] = json!("corrupt");
                if let Some((_, missing)) = split {
                    raw["attempt"] = Value::Null;
                    raw["drops"][0].as_object_mut().unwrap().remove(missing);
                }
            })
            .await?;
            let run = renewed_aside(run, at).await?.restarted().await?;
            let after = hub.doc_get(KEY).await?.unwrap().value;
            assert_eq!(after["attempt"], original["attempt"]);
            assert_eq!(after["train_gate"], before["train_gate"]);
            assert_eq!(after["asks"], before["asks"]);
            if split.is_some() {
                let kept = hub
                    .doc_keys("doc.lander.unread.dropped.demo.aside.")
                    .await?;
                assert_eq!(kept.len(), 1);
                assert_eq!(
                    hub.doc_get(&kept[0]).await?.unwrap().value,
                    before["drops"][0]
                );
            }
            let mut journal = Journal::acquire(hub, "demo", "third", TTL).await?;
            let remote = run.fleet.rig.restart().await?;
            assert!(journal.finish(&remote).await.is_err());
            assert_eq!(landings(&run.hub), [34]);
            set_train_aside(&run, &mut journal, "second", &was, &third, true).await?;
            journal.finish(&remote).await?;
            assert_eq!(landings(&run.hub), [34, 35, 36]);
            suffixes(&run, true);
            assert!(journal.queue().asks().is_empty());
            assert!(attempts(&run.fleet.rig.primary).is_empty());
            run.running.stop().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn renewal_cannot_publish_a_foreign_confirmation_with_a_lost_ask() -> Result<()> {
        let run = aside_after_first(false).await?;
        replace_primary(&run, true).await?;
        deferred_aside(run, |raw| {
            raw["attempt"] = Value::Null;
            raw["asks"][1]["revision"] = Value::Null;
        })
        .await
    }

    #[tokio::test]
    async fn failback_uses_the_confirmation_bound_to_the_new_fence() -> Result<()> {
        let (run, mut journal) = on_replacement(false).await?;
        let receiver = run.fleet.rig.restart().await?.identity().await?;
        let other = replace_primary(&run, false).await?;
        set_train_aside(&run, &mut journal, "second", &receiver, &other, true).await?;
        std::fs::write(run.fleet.rig.primary.path().join("hooks/id"), &receiver)?;
        set_train_aside(&run, &mut journal, "third", &other, &receiver, true).await?;
        let run = cut_aside(run, journal, 1).await?;
        repaired_aside(run, |raw| raw["attempt"] = Value::Null).await
    }

    #[tokio::test]
    async fn archived_confirmation_survives_an_incomplete_duplicate() -> Result<()> {
        let run = aside_after_first(false).await?;
        let hub = run.fleet.hub("lander");
        let key = "doc.lander.dropped.demo.aside";
        let drop = hub.doc_get(KEY).await?.unwrap().value["drops"][0].clone();
        hub.doc_create(key, drop.clone()).await?;
        repaired_aside(run, |raw| {
            raw["attempt"]["state"] = json!("damaged");
            raw["drops"][0].as_object_mut().unwrap().remove("confirmed");
        })
        .await?;
        assert_eq!(hub.doc_get(key).await?.unwrap().value, drop);
        Ok(())
    }

    #[tokio::test]
    async fn verified_confirmation_repairs_a_changed_attempt_and_lost_entry() -> Result<()> {
        let run = aside_after_first(false).await?;
        repaired_aside(run, |raw| {
            lower_bound(raw);
            raw["asks"].as_array_mut().unwrap().remove(1);
        })
        .await
    }

    #[tokio::test]
    async fn verified_confirmation_after_finish_needs_no_gate() -> Result<()> {
        let (run, mut journal) = on_replacement(false).await?;
        journal.finish(&run.fleet.rig.restart().await?).await?;
        journal.release().await?;
        repaired_aside(run, |raw| {
            assert!(raw["train_gate"].is_null());
            raw["attempt"]["state"] = json!("damaged");
            raw["attempt"]["train"]
                .as_object_mut()
                .unwrap()
                .remove("aside");
        })
        .await
    }

    async fn renewed_aside(run: Run, at: u64) -> Result<Run> {
        use super::super::queue_renew::{done, renewal};
        let mut run = run.restarted().await?;
        tokio::select! {
            reply = renewal(&run.fleet, at) => done(reply?),
            _ = run.running.wait(|s| s.deferred.iter().any(|id| id == "renew-1")) => panic!("verified set-aside deferred"),
        }
        Ok(run)
    }

    async fn repaired_aside(run: Run, change: impl FnOnce(&mut Value)) -> Result<()> {
        let first = stated(&run.hub, LANDED)[0].clone();
        let (at, _) = super::super::queue_renew::edit(&run.fleet, change).await?;
        let run = renewed_aside(run, at).await?;
        assert_eq!(landings(&run.hub), [34, 35, 36]);
        let events = stated(&run.hub, LANDED);
        assert_eq!(events[0], first);
        suffixes(&run, true);
        for m in events {
            assert_eq!(m.body["review"]["revision"], 31);
        }
        assert_eq!(run.fleet.asks().await?, json!([]));
        assert!(attempts(&run.fleet.rig.primary).is_empty());
        run.running.stop().await?;
        Ok(())
    }

    async fn decide_train(run: &Run, receiver: String, pushed: bool) -> Result<Journal> {
        let mut journal = Journal::acquire(run.fleet.hub("lander"), "demo", "restart", TTL).await?;
        set_train_aside(
            run,
            &mut journal,
            "aside",
            &run.fleet.rig.receiver,
            &receiver,
            pushed,
        )
        .await?;
        Ok(journal)
    }

    async fn set_train_aside(
        run: &Run,
        journal: &mut Journal,
        by: &str,
        was: &str,
        receiver: &str,
        pushed: bool,
    ) -> Result<()> {
        use hgl_ai_lander::overrides::{Aside, Outcome};
        let h = run.fleet.hub("lander");
        let remote = run.fleet.rig.restart().await?;
        let record = journal.record().unwrap();
        let ask = &record.ask;
        let item =
            json!({"repo":"demo","id":ask.request,"at":ask.revision,"pr":ask.pr,"head":ask.head});
        let named = Aside {
            attempt: record.nonce.clone(),
            was: was.into(),
            receiver: receiver.into(),
            outcome: Some(if pushed {
                Outcome::Landed
            } else {
                Outcome::Missed
            }),
        };
        let raw = h.doc_get(KEY).await?.unwrap().value;
        let members = raw["attempt"]["train"]["attempt"]["land"]["members"].as_array();
        let members: Vec<_> = members.unwrap().iter().map(|m| m["pr"].clone()).collect();
        let tail = h.stream_state("evt.>").await?;
        let (_, aside) = journal
            .set_aside(by, &item, &tail, &remote, &named, &|| Ok(()))
            .await?;
        assert_eq!(aside["members"], json!(members));
        Ok(())
    }

    #[tokio::test]
    async fn set_aside_of_the_active_entry_decides_the_whole_train() -> Result<()> {
        for pushed in [false, true] {
            let (run, _) = dispatched(pushed).await?;
            let remote = run.fleet.rig.restart().await?;
            let mut journal = decide_train(&run, run.fleet.rig.receiver.clone(), pushed).await?;
            if pushed {
                journal.finish(&remote).await?;
                assert_eq!(landings(&run.hub), [34, 35, 36]);
                suffixes(&run, true);
                assert!(journal.queue().asks().is_empty());
            } else {
                assert!(landings(&run.hub).is_empty());
                let prs: Vec<_> = journal.queue().asks().iter().map(|a| a.pr).collect();
                assert_eq!(prs, [34, 35]);
            }
            assert!(attempts(&run.fleet.rig.primary).is_empty());
            run.running.stop().await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_different_primary_or_a_prefix_only_cannot_settle_a_train() -> Result<()> {
        let (run, members) = dispatched(true).await?;
        let rig = &run.fleet.rig;
        let remote = rig.restart().await?;
        let mut journal = Journal::acquire(run.fleet.hub("lander"), "demo", "restart", TTL).await?;
        let before = run.fleet.on(MARK).await?;
        let identity = rig.primary.path().join("hooks/id");
        std::fs::write(&identity, "a".repeat(32))?;
        let error = journal.recover(&remote).await.unwrap_err();
        assert!(error.to_string().contains("not bound"), "{error}");
        assert_eq!(run.fleet.on(MARK).await?, before);
        std::fs::write(&identity, &rig.receiver)?;
        rig.primary
            .run_checked(&["update-ref", MAIN, &members[0].merge], None, None)
            .await?;
        let error = journal.recover(&remote).await.unwrap_err();
        assert!(error.to_string().contains("prefix"), "{error}");
        assert!(journal.outstanding());
        assert!(landings(&run.hub).is_empty());
        assert!(attempts(&rig.primary).is_empty());
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn no_train_push_leaves_every_ask_and_a_fenced_miss() -> Result<()> {
        let (run, members) = dispatched(false).await?;
        let remote = run.fleet.rig.restart().await?;
        let mut journal = Journal::acquire(run.fleet.hub("lander"), "demo", "restart", TTL).await?;
        let before = run.fleet.on(MARK).await?;
        assert!(journal.recover(&remote).await?.is_none());
        assert_ne!(run.fleet.on(MARK).await?, before);
        assert_eq!(run.fleet.on(MAIN).await?, members[0].main);
        assert_eq!(journal.queue().asks().len(), 3);
        assert!(journal.queue().asks().iter().all(|a| !a.under_way));
        let doc = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
        assert_eq!(doc["train_gate"]["members"].as_array().unwrap().len(), 3);
        assert!(doc.get("train_refusals").is_none());
        assert_eq!(doc["train_jobs"].as_object().unwrap().len(), 2);
        assert!(landings(&run.hub).is_empty());
        assert!(attempts(&run.fleet.rig.primary).is_empty());
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_manual_move_rebuilds_the_train_with_the_new_first_parents_attributes() -> Result<()>
    {
        let run = asked(Work::Pass, [THREE[0], THREE[0], THREE[2]], 6).await?;
        let before = preview(&run, &[34, 36]).await?;
        let ws = &run.fleet.rig.primary;
        let attributes = format!("{} merge=union\n", THREE[0]);
        let new = with_text(ws, &before[0].main, ".gitattributes", &attributes).await?;
        ws.run_checked(&["update-ref", MAIN, &new], None, None)
            .await?;
        let after = preview(&run, &[34, 36, 35]).await?;
        assert_eq!(after[0].main, new);
        assert_ne!(after[0].merge, before[0].merge);
        let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
        let record = &saved["train"];
        assert_eq!(record[0]["overlaps"], json!([]));
        assert_eq!(record[1]["overlaps"], json!([]));
        assert_eq!(record[2]["overlaps"], json!([34]));
        assert_eq!(record[2]["staged"], json!(after[2]));
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_conflict_waits_beside_the_five_clean_merges_and_names_its_member() -> Result<()> {
        let files = [
            THREE[0],
            THREE[1],
            THREE[2],
            THREE[1],
            "units/demo/src/b",
            "units/next/src/b",
        ];
        let rig = rig_with(&CHECKS, &[(files[0], "2\n")]).await?;
        let run = asked_of(set_up(rig, Work::Pass, 6).await?, &files, "").await?;
        let order = [34, 35, 36, 38, 39];
        let train = preview(&run, &order).await?;
        let conflict = told(&run.hub, 37).pop().unwrap();
        assert_eq!(
            row(&conflict, 6),
            ("missing", "conflicts with #35 in the train")
        );
        assert_eq!(row(&conflict, 9).0, "missing");
        let run = run.restarted().await?;
        assert_eq!(preview(&run, &order).await?, train);
        stack::leaves(&run, 35).await?;
        preview(&run, &[34, 36, 38, 39, 37]).await?;
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_missing_receipt_keeps_one_out_then_it_joins_last_even_after_restart() -> Result<()> {
        let files = ["src/a", "src/b", "src/c"];
        let rig = super::super::repository::change("", None, &[files[0]]).await?;
        let set = set_up(rig, Work::Slow("repository"), 6).await?;
        let rows = "[github.gate.demo.units.repository]\nverdicts=['linux-x86_64','macos-arm64']\n";
        Fleet::rows(set.0.dir.path(), rows)?;
        let late = "evt.roles.receipt";
        let run = asked_of(set, &files, late).await?;
        let one = preview(&run, &[35]).await?;
        let first = told(&run.hub, 34).pop().unwrap();
        assert_eq!(row(&first, 2).0, "missing");
        // This policy needs the exact first parent. The receipt for the
        // published main cannot admit a change above #35.
        let third = told(&run.hub, 36).pop().unwrap();
        assert_eq!(row(&third, 2).0, "holds");
        assert!(row(&third, 9).1.contains("needs current"));
        assert!(row(&third, 9).1.contains(&one[0].merge));
        let mut facts = run.fleet.facts().await?;
        facts.retain(|m| m.env.kind == late);
        let review = |m: &mut Message, main: &str, request| {
            m.env.id = format!("review-{request}");
            m.body["main"] = json!(main);
            m.body["receipt_checkout"]["main"] = json!(main);
            m.body["receipt_checkout"]["request"] = json!(request);
        };
        let head = run.fleet.on("refs/pull/36/head").await?;
        let mut third = for_other(&facts, &run.fleet.rig.staged.head, &head, 2);
        review(&mut third[0], &one[0].merge, 101);
        run.fleet.publish(&third).await?;
        let early = preview(&run, &[35, 36]).await?;
        review(&mut facts[0], &early[1].merge, 102);
        run.fleet.publish(&facts).await?;
        caught_up(&run).await?;
        let run = run.restarted().await?;
        let all = preview(&run, &[35, 36, 34]).await?;
        assert_eq!(&all[..2], early);
        let (gated, _) = run.lander.preview_train_gate("demo").await?;
        assert_eq!(gated, all);
        pass_tip(&run, &gated[2]).await?;
        assert!(run.lander.exercise_train("demo").await?);
        assert_eq!(landings(&run.hub), [35, 36, 34]);
        let events = stated(&run.hub, LANDED);
        for event in &events {
            let review = &event.body["review"];
            let seq = review["stages"][0]["seq"].as_u64().unwrap();
            let receipt = run
                .fleet
                .hub("lander")
                .read_at(&Place::new("EVT", seq))
                .await?
                .unwrap();
            assert_eq!(
                receipt.env.about.as_ref().unwrap().head,
                event.env.about.as_ref().unwrap().head
            );
            assert_eq!(review["revision"], events[0].body["review"]["revision"]);
        }
        run.running.stop().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_drop_during_judgement_invalidates_the_whole_preview() -> Result<()> {
        let run = asked(Work::Pass, THREE, 6).await?;
        caught_up(&run).await?;
        let questions = run.fleet.rig.primary.path().join("hooks/questions");
        std::fs::write(&questions, "")?;
        {
            let mut round = std::pin::pin!(run.lander.preview_train("demo"));
            let judging = super::super::queue_renew::held_at(
                &run.hub,
                round.as_mut(),
                "get:doc.rules.rules",
                |_| {
                    std::fs::read_to_string(&questions)
                        .unwrap()
                        .lines()
                        .any(|pr| pr == "34")
                },
            )
            .await;
            stack::leaves(&run, 34).await?;
            judging.open();
            assert!(
                round
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("queue changed")
            );
        }
        assert!(stated(&run.hub, STATUS).is_empty());
        preview(&run, &[35, 36]).await?;
        run.running.stop().await?;
        Ok(())
    }
}
