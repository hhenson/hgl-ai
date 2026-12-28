//! A red stack goes on without a person (#6557): the service loop of the lander, live
//! settings files and real Git. The played builder decides by the members that a tip holds.
use super::live::{enable, idle};
use super::trial::{accepted, forge_list, in_order, main_is_built, pushes, requests};
use super::units::asked_for;
use super::*;
use std::collections::{BTreeMap, BTreeSet};

/// Whether this unit is red at a tip with these pull requests.
type Rule = fn(&BTreeSet<u64>, &str) -> bool;

struct Play {
    run: Run,
    base: String,
    work: Work,
    /// How the played builder and tester pass.
    pass: Work,
    /// The version of the mark: 4 for units, 2 for a repository without them.
    mark: u64,
    red: Rule,
    /// The requests that have an answer.
    done: BTreeSet<String>,
}

fn figures(run: &Run, builds: u32) -> Result<()> {
    enable(run, 16, 4)?;
    run.fleet.figures(&format!(
        "red_builds={builds}\nretry_seconds={RETRY}\nlease_seconds={}",
        3 * RETRY
    ))
}

/// One pull request for each of these files, from 34 on, in one stack.
async fn stack_of(files: &[&str], work: Work, builds: u32, red: Rule) -> Result<Play> {
    let rig = rig_with(&CHECKS, &[(files[0], "2\n")]).await?;
    let set = set_up(rig, Work::Queued, 6).await?;
    let (run, _) = split_asks(set, files, "", files.len(), None).await?;
    caught_up(&run).await?;
    forge_list(&run, true)?;
    figures(&run, builds)?;
    idle(&run).await;
    let base = run.fleet.on(MAIN).await?;
    Ok(Play {
        run,
        base,
        work,
        pass: Work::Pass,
        mark: 4,
        red,
        done: BTreeSet::new(),
    })
}

impl Play {
    /// The pull requests that this gate has beyond its base.
    async fn members(&self, job: &Message) -> Result<BTreeSet<u64>> {
        let [base, head] = ["base", "head"].map(|key| job.body[key].as_str().unwrap());
        let range = format!("{base}..{head}");
        let log = ["log", "--first-parent", "--format=%s", &range];
        let ws = &self.run.fleet.rig.primary;
        let text = ws.run_checked(&log, None, None).await?;
        let pr = |line: &str| {
            let (pr, _) = line.strip_prefix("Batch: merge #")?.split_once(' ')?;
            pr.parse().ok()
        };
        Ok(text.lines().map(|line| pr(line).unwrap()).collect())
    }

    /// End the work of each request that is open.
    async fn answer(&mut self) -> Result<()> {
        for job in requests(&self.run) {
            if !self.done.insert(job.env.id.clone()) {
                continue;
            }
            let members = self.members(&job).await?;
            let work = match (self.red)(&members, job.body["unit"].as_str().unwrap()) {
                true => self.work,
                false => self.pass,
            };
            let [base, head] = ["base", "head"].map(|key| job.body[key].as_str().unwrap());
            let ws = &self.run.fleet.rig.primary;
            let tree = ws.merge_tree(base, head).await?.unwrap();
            // The real builder ends its record before it says that it did not run.
            if work == Work::NotRun {
                let hub = self.run.fleet.hub("builder");
                let key = format!("doc.builder.build.{}", job.body["id"].as_str().unwrap());
                let mut doc = hub.doc_get(&key).await?.unwrap();
                doc.value["status"] = json!("not-run");
                hub.doc_update(&key, doc.value, doc.revision).await?;
            }
            answer_jobs(&self.run, &[job], &tree, work).await?;
        }
        Ok(())
    }

    /// Answer what is open, and let the lander ask for the next or say that it is done.
    async fn step(&mut self, done: impl Fn(&MemoryHub) -> bool) -> Result<bool> {
        self.answer().await?;
        let asked = requests(&self.run).len();
        let more = |hub: &MemoryHub| {
            let all: BTreeSet<_> = stated(hub, GATE).into_iter().map(|m| m.env.id).collect();
            all.len() > asked
        };
        self.run.until(|hub| done(hub) || more(hub)).await?;
        if done(&self.run.hub) {
            return Ok(true);
        }
        idle(&self.run).await;
        Ok(false)
    }

    /// With a restart before each answer.
    async fn restarted(mut self) -> Result<Self> {
        self.run = self.run.restarted().await?;
        caught_up(&self.run).await?;
        Ok(self)
    }

    /// Play on until these have landed in one push, each gate and probe after a restart.
    async fn lands(mut self, prs: &[u64]) -> Result<Self> {
        while !self.step(|hub| landings(hub).len() == prs.len()).await? {
            assert!(pushes(&self.run).is_empty());
            assert_eq!(self.run.fleet.on(MAIN).await?, self.base);
            self = self.restarted().await?;
        }
        in_order(&self.run, &self.base, prs).await?;
        assert_eq!(pushes(&self.run), [(self.mark, prs.to_vec())]);
        let main = self.run.fleet.on(MAIN).await?;
        // The newest request of each unit there: an earlier one was not run.
        let mut last = BTreeMap::new();
        for job in requests(&self.run) {
            if job.body["head"] == main {
                last.insert(job.body["unit"].as_str().unwrap().to_owned(), job);
            }
        }
        let last: Vec<_> = last.into_values().collect();
        main_is_built(&self.run, &last).await?;
        Ok(self)
    }

    /// The units and the members of each gate and probe, in the order asked for.
    async fn asked(&self) -> Result<Vec<(Vec<String>, Vec<u64>)>> {
        let mut all: Vec<(String, Vec<String>, Vec<u64>)> = Vec::new();
        for job in requests(&self.run) {
            let head = job.body["head"].as_str().unwrap().to_owned();
            let unit = job.body["unit"].as_str().unwrap().to_owned();
            match all.last_mut().filter(|(at, ..)| *at == head) {
                Some((_, units, _)) => units.push(unit),
                None => {
                    let members = self.members(&job).await?.into_iter().collect();
                    all.push((head, vec![unit], members));
                }
            }
        }
        Ok(all
            .into_iter()
            .map(|(_, units, prs)| (units, prs))
            .collect())
    }

    /// The pull requests that went back, each with what its author is told.
    fn back(&self) -> Vec<(u64, String)> {
        let of = |m: Message| {
            assert_eq!(m.body["failure"], "build_failed");
            assert_eq!(
                (&m.body["kind"], &m.body["retry"]),
                (&json!("BLOCKED"), &json!(false))
            );
            let pr = m.env.about.unwrap().pr.unwrap();
            (pr, m.body["line"].as_str().unwrap().to_owned())
        };
        stated(&self.run.hub, REFUSED).into_iter().map(of).collect()
    }

    async fn stop(self) -> Result<()> {
        Ok(self.run.running.stop().await?)
    }
}

fn row_of(units: &[&str], prs: &[u64]) -> (Vec<String>, Vec<u64>) {
    (units.iter().map(|u| u.to_string()).collect(), prs.to_vec())
}

const UNITS: [&str; 3] = [
    "units/demo/src/a",
    "units/next/src/a",
    "units/builder/src/a",
];

/// No probe: the unit has one member. It is not taken again at this head, also on a later
/// main, and no build is spent on that.
#[tokio::test]
async fn the_only_member_of_a_red_unit_goes_back_once_and_the_rest_lands_at_once() -> Result<()> {
    for work in [Work::BuildFails, Work::TestsFail] {
        let play = stack_of(&UNITS, work, 24, |prs, unit| {
            unit == "next" && prs.contains(&35)
        });
        let play = play.await?.lands(&[34, 36]).await?;
        let gates = [
            row_of(&["demo", "next", "builder"], &[34, 35, 36]),
            row_of(&["demo", "builder"], &[34, 36]),
        ];
        assert_eq!(play.asked().await?, gates);
        let back = play.back();
        let [(35, line)] = &back[..] else {
            panic!("{back:?}");
        };
        let kind = match work {
            Work::BuildFails => "build failed: ",
            _ => "tests failed: ",
        };
        assert!(
            line.contains(&format!("next linux-x86_64: {kind}")),
            "{line}"
        );
        assert!(line.contains(", step "), "{line}");

        let head = play.run.fleet.on("refs/pull/35/head").await?;
        let mut ask = play.run.fleet.landing_of("land-35-again", 35, &head);
        ask.about.as_mut().unwrap().issue = Some(13);
        accepted(&play.run, ask).await?;
        play.run
            .until(|hub| stated(hub, REFUSED).len() == 2)
            .await?;
        let again = stated(&play.run.hub, REFUSED).pop().unwrap().body;
        assert_eq!(again["request"], "land-35-again");
        assert_eq!(again["main"], play.run.fleet.on(MAIN).await?);
        assert_eq!(again["line"], *line);
        idle(&play.run).await;
        assert_eq!(play.asked().await?.len(), 2);
        assert_eq!(play.run.fleet.asks().await?, json!([]));
        play.stop().await?;
    }
    Ok(())
}

const SHARED: [&str; 6] = [
    "units/demo/src/a",
    "units/next/src/a",
    "units/demo/src/b",
    "units/demo/src/c",
    "units/builder/src/a",
    "units/demo/src/d",
];

/// Four of the six touch `demo`. A probe ends at one of them and builds `demo` alone.
#[tokio::test]
async fn several_members_of_a_red_unit_are_halved_by_builds_of_that_unit_alone() -> Result<()> {
    type Case = (Rule, u64, &'static [&'static [u64]]);
    let each: [Case; 4] = [
        (
            |prs, unit| unit == "demo" && prs.contains(&34),
            34,
            &[&[34, 35, 36], &[34]],
        ),
        (
            |prs, unit| unit == "demo" && prs.contains(&36),
            36,
            &[&[34, 35, 36], &[34]],
        ),
        (
            |prs, unit| unit == "demo" && prs.contains(&37),
            37,
            &[&[34, 35, 36], &[34, 35, 36, 37]],
        ),
        // Neither is red alone. The later one is the first with which the stack is.
        (
            |prs, unit| unit == "demo" && prs.contains(&34) && prs.contains(&39),
            39,
            &[&[34, 35, 36], &[34, 35, 36, 37]],
        ),
    ];
    for (rule, culprit, probes) in each {
        let rest: Vec<_> = (34..40).filter(|pr| *pr != culprit).collect();
        let play = stack_of(&SHARED, Work::BuildFails, 24, rule).await?;
        let play = play.lands(&rest).await?;
        let mut gates = vec![row_of(
            &["demo", "next", "builder"],
            &[34, 35, 36, 37, 38, 39],
        )];
        gates.extend(probes.iter().map(|prs| row_of(&["demo"], prs)));
        let asked = play.asked().await?;
        assert_eq!(asked[..gates.len()], gates, "#{culprit}");
        assert_eq!(asked[gates.len()..].len(), 1, "{asked:?}");
        assert_eq!(asked[gates.len()].1, rest);
        let back = play.back();
        let [(pr, line)] = &back[..] else {
            panic!("{back:?}");
        };
        assert_eq!(*pr, culprit);
        // The earlier ones of `demo` alone.
        let before = match culprit {
            34 => None,
            36 => Some("(it passes with only the changes before this one, #34: "),
            37 => Some("(it passes with only the changes before this one, #34, #36: "),
            _ => Some("(it passes with only the changes before this one, #34, #36, #37: "),
        };
        assert_eq!(line.contains("(it passes with only"), before.is_some());
        assert!(line.contains(before.unwrap_or_default()), "{line}");
        play.stop().await?;
    }
    Ok(())
}

/// As hgl-compiler: no units, so everybody is a suspect. From there is also the case of
/// 2026-12-28 (#4013 and #4032): each of two passes without the other, and a test that neither
/// has changed fails with both. The later one goes back.
async fn later_of_two(red: Rule, culprit: u64, probes: &[&[u64]]) -> Result<()> {
    let files = ["src/a", "src/b", "src/c", "src/d", "src/e", "src/f"];
    let (run, _) = repository(&files, files.len()).await?;
    enable(&run, 16, 4)?;
    idle(&run).await;
    let play = Play {
        base: run.fleet.on(MAIN).await?,
        run,
        work: Work::TestsFail,
        pass: PASS,
        mark: 2,
        red,
        done: BTreeSet::new(),
    };
    let rest: Vec<_> = (34..40).filter(|pr| *pr != culprit).collect();
    let play = play.lands(&rest).await?;
    // The two platforms of each gate and probe.
    let both = ["repository"; 2];
    let mut gates = vec![row_of(&both, &[34, 35, 36, 37, 38, 39])];
    gates.extend(probes.iter().map(|prs| row_of(&both, prs)));
    gates.push(row_of(&both, &rest));
    assert_eq!(play.asked().await?, gates);
    let back = play.back();
    let [(pr, line)] = &back[..] else {
        panic!("{back:?}");
    };
    assert_eq!(*pr, culprit);
    let before: Vec<_> = (34..culprit).map(|pr| format!("#{pr}")).collect();
    let said = format!(
        "(it passes with only the changes before this one, {}: ",
        before.join(", ")
    );
    assert!(line.contains(&said), "{line}");
    assert!(line.contains(", step "), "{line}");
    play.stop().await
}

#[tokio::test]
async fn without_units_the_later_of_two_neighbours_in_the_first_half_goes_back() -> Result<()> {
    let red: Rule = |prs, _| prs.contains(&34) && prs.contains(&35);
    later_of_two(red, 35, &[&[34, 35, 36], &[34], &[34, 35]]).await
}

#[tokio::test]
async fn without_units_the_later_of_two_goes_back_where_the_halves_part_them() -> Result<()> {
    let red: Rule = |prs, _| prs.contains(&36) && prs.contains(&37);
    later_of_two(red, 37, &[&[34, 35, 36], &[34, 35, 36, 37]]).await
}

#[tokio::test]
async fn without_units_the_later_of_two_goes_back_with_others_between_them() -> Result<()> {
    let red: Rule = |prs, _| prs.contains(&35) && prs.contains(&38);
    let probes: [&[u64]; 3] = [&[34, 35, 36], &[34, 35, 36, 37], &[34, 35, 36, 37, 38]];
    later_of_two(red, 38, &probes).await
}

/// Two faults in two units need one more gate and not two.
#[tokio::test]
async fn the_members_of_two_red_units_go_back_together() -> Result<()> {
    let red: Rule =
        |prs, unit| unit == "demo" && prs.contains(&34) || unit == "builder" && prs.contains(&36);
    let play = stack_of(&UNITS, Work::TestsFail, 24, red).await?;
    let play = play.lands(&[35]).await?;
    let gates = [
        row_of(&["demo", "next", "builder"], &[34, 35, 36]),
        row_of(&["next"], &[35]),
    ];
    assert_eq!(play.asked().await?, gates);
    let mut back: Vec<_> = play.back().into_iter().map(|(pr, _)| pr).collect();
    back.sort_unstable();
    assert_eq!(back, [34, 36]);
    play.stop().await
}

/// `main` itself is red, so each member of the unit looks at fault. The figure ends that. A
/// restart does not begin the count anew, and a higher figure goes on by itself.
#[tokio::test]
async fn past_the_figure_the_train_waits_and_health_names_it() -> Result<()> {
    let red: Rule = |_, unit| unit == "demo";
    // One probe and the next whole gate of three units are the four.
    let mut play = stack_of(&SHARED, Work::BuildFails, 4, red).await?;
    let waits = |hub: &MemoryHub| {
        let last = told(hub, 39).pop();
        last.is_some_and(|m| row(&m, 5).1.contains("figures.red_builds is 4"))
    };
    while !play.step(waits).await? {
        play = play.restarted().await?;
    }
    let asked = play.asked().await?;
    let back = play.back().len();
    assert!((1..4).contains(&back), "{asked:?}");
    let health = health(&play.run.fleet).await?;
    assert!(health.contains("the train waits for a person"), "{health}");
    assert!(
        health.contains("demo linux-x86_64: build failed"),
        "{health}"
    );

    let play = play.restarted().await?;
    idle(&play.run).await;
    assert_eq!(play.asked().await?, asked);
    assert_eq!(play.back().len(), back);
    assert!(pushes(&play.run).is_empty());

    figures(&play.run, 24)?;
    let play = play.lands(&[35, 38]).await?;
    assert_eq!(play.back().len(), 4);
    play.stop().await
}

/// As before #6557: nobody is set aside, and a drop is the way out.
#[tokio::test]
async fn with_a_figure_of_zero_a_person_drops_the_member() -> Result<()> {
    let red: Rule = |prs, unit| unit == "next" && prs.contains(&35);
    let mut play = stack_of(&UNITS, Work::BuildFails, 0, red).await?;
    let waits = |hub: &MemoryHub| {
        let last = told(hub, 34).pop();
        last.is_some_and(|m| row(&m, 5).1.contains("figures.red_builds is 0"))
    };
    assert!(play.step(waits).await?);
    assert!(play.back().is_empty());
    assert_eq!(requests(&play.run).len(), 3);
    stack::leaves(&play.run, 35).await?;
    let play = play.restarted().await?;
    let play = play.lands(&[34, 36]).await?;
    assert_eq!(asked_for(&requests(&play.run)[3..]), ["demo", "builder"]);
    play.stop().await
}

/// A build that no host ran is nobody's fault. The same stack stays, and that pair alone is
/// asked for again after the wait. The figure bounds that too.
#[tokio::test]
async fn work_that_was_not_run_is_asked_for_again_and_nobody_goes_back() -> Result<()> {
    let red: Rule = |_, unit| unit == "next";
    for builds in [24, 2] {
        let mut play = stack_of(&UNITS, Work::NotRun, builds, red).await?;
        let tip = requests(&play.run)[0].body["head"].clone();
        let waits = |hub: &MemoryHub| {
            let last = told(hub, 34).pop();
            last.is_some_and(|m| row(&m, 5).1.contains("figures.red_builds is 2"))
        };
        for tries in 1..=2 {
            play.answer().await?;
            idle(&play.run).await;
            // Not before its time.
            assert_eq!(requests(&play.run).len(), 2 + tries);
            assert!(!play.step(waits).await?);
            play = play.restarted().await?;
            let all = requests(&play.run);
            assert_eq!(all.len(), 3 + tries);
            assert_eq!(all[2 + tries].body["unit"], "next");
            assert_eq!(all[2 + tries].body["head"], tip);
        }
        if builds == 2 {
            assert!(play.step(waits).await?);
            let health = health(&play.run.fleet).await?;
            assert!(health.contains("next linux-x86_64: not run"), "{health}");
            assert_eq!(requests(&play.run).len(), 5);
            assert!(pushes(&play.run).is_empty());
        } else {
            play.red = |_, _| false;
            play = play.lands(&[34, 35, 36]).await?;
            assert_eq!(requests(&play.run).len(), 5);
        }
        assert!(play.back().is_empty());
        play.stop().await?;
    }
    Ok(())
}
