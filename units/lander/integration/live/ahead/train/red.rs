//! A red stack goes on without a person (#6557): the service loop of the lander, live
//! settings files and real Git. The played builder decides by the members that a tip holds.
use super::super::super::queue_renew::{edit, held_at, last_of};
use super::super::super::risk::pull_labelled;
use super::live::{enable, idle};
use super::trial::{accepted, forge_list, in_order, main_is_built, pushes, requests};
use super::units::asked_for;
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::pin::pin;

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
    let (play, _) = stack_with_waiting(files, files.len(), work, builds, red).await?;
    Ok(play)
}

async fn stack_with_waiting(
    files: &[&str],
    first: usize,
    work: Work,
    builds: u32,
    red: Rule,
) -> Result<(Play, Vec<Draft>)> {
    let rig = rig_with(&CHECKS, &[(files[0], "2\n")]).await?;
    let set = set_up(rig, Work::Queued, 6).await?;
    let (run, later) = split_asks(set, files, "", first, None).await?;
    caught_up(&run).await?;
    forge_list(&run, true)?;
    figures(&run, builds)?;
    idle(&run).await;
    let base = run.fleet.on(MAIN).await?;
    let play = Play {
        run,
        base,
        work,
        pass: Work::Pass,
        mark: 4,
        red,
        done: BTreeSet::new(),
    };
    Ok((play, later))
}

/// The same in a repository without units, as hgl-compiler: everybody is a suspect. Each gate
/// has two platforms, and a probe has the failed one alone.
async fn whole_stack_of(files: &[&str], work: Work, builds: u32, red: Rule) -> Result<Play> {
    let (run, _) = repository(files, files.len()).await?;
    figures(&run, builds)?;
    idle(&run).await;
    Ok(Play {
        base: run.fleet.on(MAIN).await?,
        run,
        work,
        pass: PASS,
        mark: 2,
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
        asides_follow(&self.run.hub);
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

    /// Ask for the landing of this head once more, as the coordinator does.
    async fn asks_again(&self, pr: u64, id: &str) -> Result<()> {
        let head = self.run.fleet.on(&format!("refs/pull/{pr}/head")).await?;
        let mut ask = self.run.fleet.landing_of(id, pr, &head);
        ask.about.as_mut().unwrap().issue = Some(pr - 22);
        accepted(&self.run, ask).await
    }

    /// The same, and it goes back at once with the same words and no build.
    async fn is_refused_again(&self, pr: u64, id: &str) -> Result<()> {
        let (asked, before) = (requests(&self.run).len(), self.back());
        let line = &before.iter().rfind(|(of, _)| *of == pr).unwrap().1;
        self.asks_again(pr, id).await?;
        let more = |hub: &MemoryHub| stated(hub, REFUSED).len() > before.len();
        self.run.until(more).await?;
        let again = stated(&self.run.hub, REFUSED).pop().unwrap().body;
        assert_eq!(again["request"], id);
        assert_eq!(again["main"], self.run.fleet.on(MAIN).await?);
        assert_eq!(again["line"], *line);
        idle(&self.run).await;
        assert_eq!(requests(&self.run).len(), asked);
        assert_eq!(self.run.fleet.asks().await?, json!([]));
        Ok(())
    }

    /// The author's Ready at the head that this pull request has, or the operator's step.
    async fn is_ready_again(&self, pr: u64, operator: bool) -> Result<()> {
        let head = self.run.fleet.on(&format!("refs/pull/{pr}/head")).await?;
        let mut about = self.run.fleet.landing_of("ready", pr, &head).about.unwrap();
        about.issue = Some(pr - 22);
        let (who, event) = match operator {
            true => {
                let body = json!({"trigger":1,"rule":"ready-review","action":"land","to":null,
                    "reason":"the operator: main was at fault","candidates":[],
                    "state":"applied","override":{"request":"ov-1"}});
                let event = Draft::new("evt.coordinator.decision", body).v(2);
                ("coordinator", event)
            }
            false => {
                let body = json!({"text":"claude: Ready again"});
                let author = hgl_ai_kit::Seat::Worker {
                    repo: "demo".into(),
                    issue: pr - 22,
                    role: "impl".into(),
                };
                let event = Draft::new("evt.roles.ready", body);
                let event = event.from_parts(author, "implementor");
                ("bridge.host-a", event)
            }
        };
        self.run.fleet.hub(who).publish(event.about(about)).await?;
        Ok(())
    }

    async fn stop(self) -> Result<()> {
        Ok(self.run.running.stop().await?)
    }
}

/// Each document that keeps a visit out was in a decision that the lease fenced.
fn asides_follow(hub: &MemoryHub) {
    let mut decided = Vec::new();
    for write in hub.writes() {
        if write.name == KEY {
            decided.push(write.value["refusal"]["aside"].clone());
        } else if write.name.starts_with("doc.lander.aside.") {
            let row = json!({"key":write.name, "row":write.value});
            assert!(decided.contains(&row), "{row}");
        }
    }
}

/// A line 5 of this pull request ends the wait for the builder.
fn holds(hub: &MemoryHub, pr: u64, what: &str) -> bool {
    let last = told(hub, pr).pop();
    last.is_some_and(|m| row(&m, 5).1.contains(what))
}

fn row_of(units: &[&str], prs: &[u64]) -> (Vec<String>, Vec<u64>) {
    (units.iter().map(|u| u.to_string()).collect(), prs.to_vec())
}

/// What the author at fault is told of the earlier changes, up to the failed work.
fn passes_with_only(before: &str) -> String {
    format!(" (passes with only {before}; fails with this change): ")
}

const UNITS: [&str; 3] = [
    "units/demo/src/a",
    "units/next/src/a",
    "units/builder/src/a",
];

/// The stack with it fails, and the one right below it passes by its whole gate. It is not
/// taken again at this head by itself, also on a later main, and no build is spent on that.
#[tokio::test]
async fn the_only_member_of_a_red_unit_goes_back_once_and_the_rest_lands() -> Result<()> {
    for work in [Work::BuildFails, Work::TestsFail] {
        let play = stack_of(&UNITS, work, 24, |prs, unit| {
            unit == "next" && prs.contains(&35)
        });
        let play = play.await?.lands(&[34, 36]).await?;
        let gates = [
            row_of(&["demo", "next", "builder"], &[34, 35, 36]),
            row_of(&["next"], &[34, 35]),
            row_of(&["demo"], &[34]),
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
        assert!(line.contains(": step "), "{line}");

        play.is_refused_again(35, "land-35-again").await?;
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

/// Four of the six touch `demo`. A probe builds that alone, also at the tip right below the
/// one at fault.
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
            &[&[34, 35, 36], &[34], &[34, 35]],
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
            &[&[34, 35, 36], &[34, 35, 36, 37], &[34, 35, 36, 37, 38]],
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
        // The probe right below the last member and the gate of what is left have one tip.
        if culprit == 39 {
            gates.pop();
        }
        let (last, first) = asked.split_last().unwrap();
        assert_eq!(first, gates, "#{culprit}");
        assert_eq!(last.1, rest);
        let back = play.back();
        let [(pr, line)] = &back[..] else {
            panic!("{back:?}");
        };
        assert_eq!(*pr, culprit);
        let before: Vec<_> = (34..culprit).map(|pr| format!("#{pr}")).collect();
        let said = passes_with_only(&before.join(", "));
        assert_eq!(line.contains(&said), !before.is_empty(), "{line}");
        assert_eq!(line.contains("passes with"), !before.is_empty(), "{line}");
        play.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_mixed_train_can_probe_the_prefix_that_needed_no_tests_alone() -> Result<()> {
    let mut play =
        whole_stack_of(&FILES[..3], Work::TestsFail, 24, |prs, _| prs.contains(&35)).await?;
    play.mark = 5;
    super::flow::waive_tests(&play.run, 34).await?;
    let play = play.lands(&[34, 36]).await?;
    assert!(
        play.asked()
            .await?
            .contains(&row_of(&["repository"], &[34]))
    );
    play.stop().await
}

/// From hgl-compiler is also the case of 2026-12-28 (#4013 and #4032): each of two passes
/// without the other, and a test that neither has changed fails with both. The later one goes
/// back.
async fn later_of_two(red: Rule, culprit: u64, probes: &[&[u64]]) -> Result<()> {
    let files = ["src/a", "src/b", "src/c", "src/d", "src/e", "src/f"];
    let play = whole_stack_of(&files, Work::TestsFail, 24, red).await?;
    let rest: Vec<_> = (34..40).filter(|pr| *pr != culprit).collect();
    let play = play.lands(&rest).await?;
    let both = ["repository"; 2];
    let mut gates = vec![row_of(&both, &[34, 35, 36, 37, 38, 39])];
    gates.extend(probes.iter().map(|prs| row_of(&both[..1], prs)));
    gates.push(row_of(&both, &rest));
    assert_eq!(play.asked().await?, gates);
    let back = play.back();
    let [(pr, line)] = &back[..] else {
        panic!("{back:?}");
    };
    assert_eq!(*pr, culprit);
    let before: Vec<_> = (34..culprit).map(|pr| format!("#{pr}")).collect();
    let said = passes_with_only(&before.join(", "));
    assert!(line.contains(&said), "{line}");
    assert!(line.contains(": step "), "{line}");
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

/// One search finds one of them. What is left is red again, and then the other goes back.
#[tokio::test]
async fn the_members_of_two_red_units_go_back_one_after_the_other() -> Result<()> {
    let red: Rule =
        |prs, unit| unit == "demo" && prs.contains(&34) || unit == "builder" && prs.contains(&36);
    let play = stack_of(&UNITS, Work::TestsFail, 24, red).await?;
    let play = play.lands(&[35]).await?;
    let gates = [
        row_of(&["demo", "next", "builder"], &[34, 35, 36]),
        row_of(&["demo"], &[34]),
        row_of(&["next", "builder"], &[35, 36]),
        // The probe right below #36 and the gate of what is left have one tip.
        row_of(&["next", "next"], &[35]),
    ];
    assert_eq!(play.asked().await?, gates);
    let back: Vec<_> = play.back().into_iter().map(|(pr, _)| pr).collect();
    assert_eq!(back, [34, 36]);
    play.stop().await
}

/// The builder adds checks of the whole checkout to each unit's gate, so that a fault of #35
/// fails with the unit of #34 or of #36, whichever is told first (review 15363). And #34 can
/// change a unit that reads the whole checkout, as `checks` does: it passes alone, and what
/// #35 adds elsewhere fails with it (review 15364). It is #35 each time.
#[tokio::test]
async fn a_unit_that_fails_for_a_change_elsewhere_does_not_blame_its_own_member() -> Result<()> {
    const ALL: &[&str] = &["demo", "next", "builder"];
    type Gate = (&'static [&'static str], &'static [u64]);
    let each: [(Rule, &[Gate]); 4] = [
        (
            |prs, _| prs.contains(&35),
            &[(&["demo"], &[34]), (&["demo"], &[34, 35])],
        ),
        (
            |prs, unit| prs.contains(&35) && (unit == "demo" || !prs.contains(&36)),
            &[(&["demo"], &[34]), (&["demo"], &[34, 35])],
        ),
        (
            |prs, unit| prs.contains(&35) && (unit == "builder" || !prs.contains(&36)),
            &[(&["demo", "next"], &[34, 35]), (&["demo"], &[34])],
        ),
        (
            |prs, unit| unit == "demo" && prs.contains(&34) && prs.contains(&35),
            &[(&["demo"], &[34]), (&["demo"], &[34, 35])],
        ),
    ];
    for (n, (red, probes)) in each.into_iter().enumerate() {
        let play = stack_of(&UNITS, Work::BuildFails, 24, red).await?;
        let play = play.lands(&[34, 36]).await?;
        let mut gates = vec![row_of(ALL, &[34, 35, 36])];
        gates.extend(probes.iter().map(|(units, prs)| row_of(units, prs)));
        gates.push(row_of(&["demo", "builder"], &[34, 36]));
        assert_eq!(play.asked().await?, gates, "{n}");
        let back = play.back();
        let [(35, line)] = &back[..] else {
            panic!("{n}: {back:?}");
        };
        assert!(line.contains(&passes_with_only("#34")), "{line}");
        play.stop().await?;
    }
    Ok(())
}

/// The decision is saved, and its holder ends before it writes the document that keeps the
/// visit out. The next holder writes that and states the refusal, each once.
#[tokio::test]
async fn a_member_is_kept_out_by_the_decision_alone() -> Result<()> {
    let red: Rule = |prs, unit| unit == "next" && prs.contains(&35);
    let mut play = stack_of(&UNITS, Work::BuildFails, 24, red).await?;
    let saved = last_of(&play.run.hub, KEY);
    let visit = saved["train_gate"]["members"][1]["visit"].as_str().unwrap();
    let digest = hgl_ai_lander::attempt::digest(visit.as_bytes());
    let aside = format!("doc.lander.aside.demo.35.{}", &digest[..24]);
    for _ in 0..2 {
        assert!(!play.step(|_| false).await?);
    }
    play.answer().await?;
    {
        let look = pin!(play.run.until(|_| false));
        held_at(&play.run.hub, look, &format!("create:{aside}"), |_| true).await;
    }
    assert!(play.back().is_empty());
    assert!(!play.run.hub.writes().iter().any(|w| w.name == aside));
    let decided = last_of(&play.run.hub, KEY);
    assert_eq!(decided["refusal"]["aside"]["key"], aside);
    assert_eq!(decided["train_red"]["builds"], 2);

    let play = play.restarted().await?.lands(&[34, 36]).await?;
    let back: Vec<_> = play.back().into_iter().map(|(pr, _)| pr).collect();
    assert_eq!(back, [35]);
    let writes = play.run.hub.writes();
    assert_eq!(writes.iter().filter(|w| w.name == aside).count(), 1);
    play.stop().await
}

/// `main` itself is red, so each member of the unit looks at fault. The figure ends that. A
/// restart does not begin the count anew, and a higher figure goes on by itself.
#[tokio::test]
async fn past_the_figure_the_train_waits_and_health_names_it() -> Result<()> {
    let red: Rule = |_, unit| unit == "demo";
    // Two probes. The rest needs three units and gets them all the same. It fails again, and
    // one more probe does not fit.
    let mut play = stack_of(&SHARED, Work::BuildFails, 2, red).await?;
    let waits = |hub: &MemoryHub| holds(hub, 39, "figures.red_builds is 2");
    while !play.step(waits).await? {
        play = play.restarted().await?;
    }
    let asked = play.asked().await?;
    assert_eq!(
        asked[1..],
        [
            row_of(&["demo"], &[34, 35, 36]),
            row_of(&["demo"], &[34]),
            row_of(&["next", "demo", "builder"], &[35, 36, 37, 38, 39]),
        ]
    );
    assert_eq!(play.back().len(), 1);
    let said = health(&play.run.fleet).await?;
    for part in [
        "the train waits for a person: 2 extra builds",
        "the next step takes 1 more",
        "hgl-ai rules set lander.figures.red_builds 3 --reason TEXT",
        "look at main and at the builder first",
    ] {
        assert!(said.contains(part), "{said}");
    }
    let hub = play.run.fleet.hub("lander");
    let rows = Journal::train_status(hub.as_ref(), Some("demo")).await?;
    let held = rows[0].held.as_ref().unwrap();
    assert_eq!((held.spent, held.next, held.figure), (2, 1, 2));
    assert!(rows[0].to_string().ends_with(&held.command));

    let play = play.restarted().await?;
    idle(&play.run).await;
    assert_eq!(play.asked().await?, asked);
    assert_eq!(play.back().len(), 1);
    assert!(pushes(&play.run).is_empty());

    figures(&play.run, 24)?;
    let play = play.lands(&[35, 38]).await?;
    assert_eq!(play.back().len(), 4);
    play.stop().await
}

/// The last probe that the figure allows is saved, and its holder ends before it is sent. The
/// next one sends the same request, and nobody is called for that.
#[tokio::test]
async fn a_probe_that_was_saved_is_sent_also_at_the_figure() -> Result<()> {
    let red: Rule = |prs, unit| unit == "next" && prs.contains(&35);
    let mut play = stack_of(&UNITS, Work::BuildFails, 1, red).await?;
    play.answer().await?;
    {
        let look = pin!(play.run.until(|_| false));
        let is_saved = |hub: &MemoryHub| {
            let doc = last_of(hub, KEY);
            doc["train_red"].is_object() && doc["train_sent"].is_object()
        };
        held_at(&play.run.hub, look, &format!("wrote:{KEY}"), is_saved).await;
    }
    assert_eq!(requests(&play.run).len(), 3);
    let saved = last_of(&play.run.hub, KEY)["train_jobs"].clone();
    let mut play = play.restarted().await?;
    assert!(!play.step(|_| false).await?);
    let probe = requests(&play.run).pop().unwrap();
    assert_eq!(requests(&play.run).len(), 4);
    assert!(saved.as_object().unwrap().contains_key(&probe.env.id));
    let said = health(&play.run.fleet).await?;
    assert!(!said.contains("waits for a person"), "{said}");

    // The one below it does not fit.
    let waits = |hub: &MemoryHub| holds(hub, 34, "the next step takes 1 more");
    assert!(play.step(waits).await?);
    assert_eq!(requests(&play.run).len(), 4);
    assert!(play.back().is_empty());
    play.stop().await
}

/// As before #6557: nobody is set aside, and a drop is the way out.
#[tokio::test]
async fn with_a_figure_of_zero_a_person_drops_the_member() -> Result<()> {
    let red: Rule = |prs, unit| unit == "next" && prs.contains(&35);
    let mut play = stack_of(&UNITS, Work::BuildFails, 0, red).await?;
    let waits = |hub: &MemoryHub| holds(hub, 34, "figures.red_builds is 0");
    assert!(play.step(waits).await?);
    assert!(play.back().is_empty());
    assert_eq!(requests(&play.run).len(), 3);
    stack::leaves(&play.run, 35).await?;
    let play = play.restarted().await?;
    let play = play.lands(&[34, 36]).await?;
    assert_eq!(asked_for(&requests(&play.run)[3..]), ["demo", "builder"]);
    play.stop().await
}

/// Set to 0 while a probe is out, neither its failure nor its pass sends anybody back.
#[tokio::test]
async fn a_figure_of_zero_ends_a_search_that_is_under_way() -> Result<()> {
    let red: Rule = |prs, unit| unit == "next" && prs.contains(&35);
    let files = [UNITS[0], UNITS[1], UNITS[2], "units/demo/src/b"];
    for probes in [1, 2] {
        let (mut play, later) = stack_with_waiting(&files, 3, Work::BuildFails, 24, red).await?;
        for _ in 0..probes {
            assert!(!play.step(|_| false).await?);
        }
        let asked = play.asked().await?;
        assert_eq!(asked.len(), 1 + probes);
        figures(&play.run, 0)?;
        play = play.restarted().await?;
        let waits = |hub: &MemoryHub| holds(hub, 34, "figures.red_builds is 0");
        assert!(play.step(waits).await?);
        assert!(play.back().is_empty());
        assert_eq!(play.asked().await?, asked);
        for ask in later {
            let reply = play.run.fleet.ask("coordinator", ask).await?;
            assert_eq!(reply.state, Said::Accepted);
        }
        play.run.until(|hub| !told(hub, 37).is_empty()).await?;
        assert!(waits(&play.run.hub));
        stack::leaves(&play.run, 37).await?;
        figures(&play.run, 24)?;
        let play = play.lands(&[34, 36]).await?;
        assert_eq!(play.back().len(), 1);
        play.stop().await?;
    }
    Ok(())
}

/// A build that no host ran is nobody's fault. The same stack stays, and that pair alone is
/// asked for again after the wait. The figure bounds that too.
#[tokio::test]
async fn work_that_was_not_run_is_asked_for_again_and_nobody_goes_back() -> Result<()> {
    let red: Rule = |_, unit| unit == "next";
    for builds in [24, 2] {
        let mut play = stack_of(&UNITS, Work::NotRun, builds, red).await?;
        let tip = requests(&play.run)[0].body["head"].clone();
        let waits = |hub: &MemoryHub| holds(hub, 34, "figures.red_builds is 2");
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

const FILES: [&str; 4] = ["src/a", "src/b", "src/c", "src/d"];

/// `main` is red, so everybody looks at fault. The first went back when the figure ended it.
#[tokio::test]
async fn without_units_the_train_waits_past_the_figure_until_that_is_higher() -> Result<()> {
    // The two platforms of the next whole gate are free. The probe after it does not fit.
    let mut play = whole_stack_of(&FILES, Work::BuildFails, 2, |_, _| true).await?;
    let waits = |hub: &MemoryHub| {
        let last = told(hub, 37).pop();
        last.is_some_and(|m| row(&m, 5).1.contains("figures.red_builds is 2"))
    };
    while !play.step(waits).await? {
        play = play.restarted().await?;
    }
    let both = ["repository"; 2];
    let gates = [
        row_of(&both, &[34, 35, 36, 37]),
        row_of(&both[..1], &[34, 35]),
        row_of(&both[..1], &[34]),
        row_of(&both, &[35, 36, 37]),
    ];
    assert_eq!(play.asked().await?, gates);
    assert_eq!(play.back().len(), 1);
    let health = health(&play.run.fleet).await?;
    assert!(health.contains("the train waits for a person"), "{health}");
    assert!(health.contains("linux-x86_64: build failed"), "{health}");

    let mut play = play.restarted().await?;
    idle(&play.run).await;
    assert_eq!(play.asked().await?, gates);
    assert_eq!(play.back().len(), 1);

    // The gate that failed counts all the same, so the search goes on to its last member.
    figures(&play.run, 24)?;
    play.red = |_, _| false;
    let play = play.lands(&[35, 36]).await?;
    let back: Vec<_> = play.back().into_iter().map(|(pr, _)| pr).collect();
    assert_eq!(back, [34, 37]);
    play.stop().await
}

#[tokio::test]
async fn without_units_a_figure_of_zero_leaves_the_drop_to_a_person() -> Result<()> {
    let red: Rule = |prs, _| prs.contains(&35);
    let mut play = whole_stack_of(&FILES[..3], Work::BuildFails, 0, red).await?;
    let waits = |hub: &MemoryHub| {
        let last = told(hub, 34).pop();
        last.is_some_and(|m| row(&m, 5).1.contains("figures.red_builds is 0"))
    };
    assert!(play.step(waits).await?);
    assert!(play.back().is_empty());
    assert_eq!(requests(&play.run).len(), 2);
    stack::leaves(&play.run, 35).await?;
    let play = play.restarted().await?.lands(&[34, 36]).await?;
    assert_eq!(requests(&play.run).len(), 4);
    play.stop().await
}

/// Neither platform has a host at first. The last member of the train is not to blame for it.
#[tokio::test]
async fn without_units_work_that_was_not_run_is_asked_for_again_within_the_figure() -> Result<()> {
    // Both are due at the same time. One alone is not sent.
    let mut play = whole_stack_of(&FILES[..3], Work::NotRun, 1, |_, _| true).await?;
    let waits = |hub: &MemoryHub| holds(hub, 34, "the next step takes 2 more");
    assert!(play.step(waits).await?);
    assert_eq!(requests(&play.run).len(), 2);
    play.stop().await?;

    for builds in [24, 2] {
        let mut play = whole_stack_of(&FILES[..3], Work::NotRun, builds, |_, _| true).await?;
        let tip = requests(&play.run)[0].body["head"].clone();
        let waits = |hub: &MemoryHub| {
            let last = told(hub, 34).pop();
            last.is_some_and(|m| row(&m, 5).1.contains("figures.red_builds is 2"))
        };
        play.answer().await?;
        idle(&play.run).await;
        // Not before its time.
        assert_eq!(requests(&play.run).len(), 2);
        assert!(!play.step(waits).await?);
        play = play.restarted().await?;
        let all = requests(&play.run);
        assert_eq!(all.len(), 4);
        for (old, again) in all.iter().zip(&all[2..]) {
            assert_eq!(again.body["head"], tip);
            assert_eq!(again.body["platform"], old.body["platform"]);
        }
        if builds == 2 {
            assert!(play.step(waits).await?);
            let health = health(&play.run.fleet).await?;
            assert!(health.contains("linux-x86_64: not run"), "{health}");
            assert!(pushes(&play.run).is_empty());
        } else {
            play.red = |_, _| false;
            play = play.lands(&[34, 35, 36]).await?;
        }
        assert_eq!(requests(&play.run).len(), 4);
        assert!(play.back().is_empty());
        play.stop().await?;
    }
    Ok(())
}

/// Two are due at the same time and one is left: neither is sent. A drop goes on.
#[tokio::test]
async fn repeats_that_do_not_fit_the_figure_together_are_not_sent() -> Result<()> {
    let red: Rule = |_, unit| unit != "demo";
    let mut play = stack_of(&UNITS, Work::NotRun, 1, red).await?;
    let waits = |hub: &MemoryHub| holds(hub, 34, "the next step takes 2 more");
    assert!(play.step(waits).await?);
    assert_eq!(requests(&play.run).len(), 3);
    let said = health(&play.run.fleet).await?;
    for unit in ["next", "builder"] {
        let part = format!("{unit} linux-x86_64: not run");
        assert!(said.contains(&part), "{said}");
    }
    play.red = |_, _| false;
    stack::leaves(&play.run, 35).await?;
    let play = play.restarted().await?.lands(&[34, 36]).await?;
    assert_eq!(requests(&play.run).len(), 5);
    play.stop().await
}

/// The repeat came before the failure, and the search has what is left after it.
#[tokio::test]
async fn a_repeat_before_the_first_failure_counts() -> Result<()> {
    let red: Rule = |prs, unit| unit == "next" && prs.contains(&35);
    let mut play = stack_of(&UNITS, Work::NotRun, 2, red).await?;
    assert!(!play.step(|_| false).await?);
    play.work = Work::BuildFails;
    let mut play = play.restarted().await?;
    assert!(!play.step(|_| false).await?);
    let waits = |hub: &MemoryHub| holds(hub, 34, "2 extra builds");
    assert!(play.step(waits).await?);
    let asked = play.asked().await?;
    let gates = [
        row_of(&["demo", "next", "builder", "next"], &[34, 35, 36]),
        row_of(&["next"], &[34, 35]),
    ];
    assert_eq!(asked, gates);
    assert!(play.back().is_empty());
    play.stop().await
}

/// The saved reply says that the builder did not take it, and the builder's record says that
/// it did. So that one counts, and once the figure is spent no other one leaves.
#[tokio::test]
async fn a_build_that_a_damaged_reply_denies_counts_when_it_was_not_run() -> Result<()> {
    for told in [json!({"Late":{}}), json!({"Refused":{"why":"damaged"}})] {
        let red: Rule = |_, unit| unit == "next";
        let mut play = stack_of(&UNITS, Work::NotRun, 1, red).await?;
        let job = requests(&play.run)
            .into_iter()
            .find(|m| m.body["unit"] == "next");
        let id = job.unwrap().env.id;
        let mut told = told.clone();
        let kind = told.as_object().unwrap().keys().next().unwrap().clone();
        told[&kind]["again"] = json!(play.run.fleet.clock.now());
        edit(&play.run.fleet, |raw| {
            raw["train_answers"][&id][1] = told;
        })
        .await?;
        play = play.restarted().await?;
        assert!(!play.step(|_| false).await?);
        assert_eq!(requests(&play.run).len(), 4);
        let waits = |hub: &MemoryHub| holds(hub, 34, "1 extra builds");
        assert!(play.step(waits).await?);
        assert_eq!(requests(&play.run).len(), 4);
        assert!(play.back().is_empty());
        play.stop().await?;
    }
    Ok(())
}

/// One that went back is taken again at the same head only by a new Ready, and then it can go
/// back once more: that Ready counts once.
#[tokio::test]
async fn without_units_a_new_ready_at_the_same_head_is_one_more_try() -> Result<()> {
    let red: Rule = |prs, _| prs.contains(&35);
    let start = || Box::pin(whole_stack_of(&FILES[..3], Work::TestsFail, 24, red));
    let play = start().await?;
    let play = play.lands(&[34, 36]).await?;
    play.is_refused_again(35, "land-35-b").await?;
    retry_after_ready(play).await
}

async fn retry_after_ready(mut play: Play) -> Result<()> {
    let asked = requests(&play.run).len();

    play = play.restarted().await?;
    play.is_ready_again(35, false).await?;
    play.asks_again(35, "land-35-c").await?;
    // The builder has a record of both before they are answered. One can be sent twice.
    let recorded = |hub: &MemoryHub| {
        let sent: BTreeSet<_> = stated(hub, GATE)
            .iter()
            .map(|m| format!("doc.builder.build.{}", m.body["id"].as_str().unwrap()))
            .collect();
        let made: BTreeSet<_> = hub.writes().into_iter().map(|w| w.name).collect();
        sent.len() == asked + 2 && sent.is_subset(&made)
    };
    play.run.until(recorded).await?;
    idle(&play.run).await;
    let back = play.back().len();
    assert!(
        play.step(|hub| stated(hub, REFUSED).len() == back + 1)
            .await?
    );
    let play = play.restarted().await?;
    play.is_refused_again(35, "land-35-d").await?;
    assert_eq!(landings(&play.run.hub), [34, 36]);
    play.stop().await
}

/// With units too, and the operator's step to land counts as a Ready does.
#[tokio::test]
async fn an_operators_step_takes_a_member_that_went_back_again() -> Result<()> {
    let red: Rule = |prs, unit| unit == "next" && prs.contains(&35);
    let play = stack_of(&UNITS, Work::BuildFails, 24, red).await?;
    let mut play = play.lands(&[34, 36]).await?;
    play.is_refused_again(35, "land-35-b").await?;
    play.is_ready_again(35, true).await?;
    play.asks_again(35, "land-35-c").await?;
    play.red = |_, _| false;
    while !play.step(|hub| landings(hub).len() == 3).await? {}
    assert_eq!(landings(&play.run.hub), [34, 36, 35]);
    assert_eq!(play.back().len(), 2);
    play.stop().await
}

/// The figure is set to 0 while a decision is under way, whose look began before that. Nobody
/// goes back, and the search goes on once it may cost something again.
#[tokio::test]
async fn a_figure_of_zero_counts_also_for_a_look_under_way() -> Result<()> {
    let red: Rule = |prs, unit| unit == "next" && prs.contains(&35);
    let mut play = stack_of(&UNITS, Work::BuildFails, 24, red).await?;
    for _ in 0..2 {
        assert!(!play.step(|_| false).await?);
    }
    let search = last_of(&play.run.hub, KEY)["train_gate"]["search"].clone();
    let build = search["failure"]["build"].as_str().unwrap();
    play.answer().await?;
    let waits = |hub: &MemoryHub| holds(hub, 34, "figures.red_builds is 0");
    {
        let mut look = pin!(play.run.until(waits));
        let point = format!("get:doc.builder.build.{build}");
        let gate = held_at(&play.run.hub, look.as_mut(), &point, |_| true).await;
        figures(&play.run, 0)?;
        gate.open();
        look.await?;
    }
    assert!(play.back().is_empty());
    figures(&play.run, 24)?;
    let play = play.lands(&[34, 36]).await?;
    assert_eq!(play.back().len(), 1);
    play.stop().await
}

/// The same while a probe is being saved: it does not leave, and is not counted.
#[tokio::test]
async fn a_probe_does_not_leave_once_the_figure_is_zero() -> Result<()> {
    let red: Rule = |prs, unit| unit == "next" && prs.contains(&35);
    let mut play = stack_of(&UNITS, Work::BuildFails, 24, red).await?;
    play.answer().await?;
    let waits = |hub: &MemoryHub| holds(hub, 34, "figures.red_builds is 0");
    {
        let mut look = pin!(play.run.until(waits));
        let is_saved = |hub: &MemoryHub| {
            let doc = last_of(hub, KEY);
            doc["train_red"].is_object() && doc["train_sent"].is_object()
        };
        let point = format!("wrote:{KEY}");
        let gate = held_at(&play.run.hub, look.as_mut(), &point, is_saved).await;
        figures(&play.run, 0)?;
        gate.open();
        look.await?;
    }
    assert_eq!(requests(&play.run).len(), 3);
    assert!(last_of(&play.run.hub, KEY)["train_sent"].is_null());
    figures(&play.run, 24)?;
    let play = play.lands(&[34, 36]).await?;
    assert_eq!(play.asked().await?.len(), 4);
    play.stop().await
}

/// One repeat is saved and not sent, and after a restart another one is due that does not fit.
/// The saved one goes out all the same, and nobody is called while it can still tell.
#[tokio::test]
async fn a_saved_repeat_is_sent_beside_one_that_does_not_fit() -> Result<()> {
    let red: Rule = |_, unit| unit != "demo";
    let play = stack_of(&UNITS, Work::NotRun, 1, red).await?;
    one_saved_and_one_due(play, |job| job.body["unit"] == "builder").await
}

#[tokio::test]
async fn without_units_a_saved_repeat_is_sent_beside_one_that_does_not_fit() -> Result<()> {
    let play = whole_stack_of(&FILES[..2], Work::NotRun, 1, |_, _| true).await?;
    one_saved_and_one_due(play, |job| job.body["platform"] == "macos").await
}

/// `later`: whose end is told only once the repeat of the other one is saved.
async fn one_saved_and_one_due(mut play: Play, later: fn(&Message) -> bool) -> Result<()> {
    let first = requests(&play.run);
    let count = first.len();
    let later = first.iter().find(|job| later(job)).unwrap();
    play.done.insert(later.env.id.clone());
    play.answer().await?;
    {
        let look = pin!(play.run.until(|_| false));
        let is_saved = |hub: &MemoryHub| {
            let jobs = &last_of(hub, KEY)["train_jobs"];
            jobs.as_object().is_some_and(|jobs| jobs.len() == count + 1)
        };
        held_at(&play.run.hub, look, &format!("wrote:{KEY}"), is_saved).await;
    }
    assert_eq!(requests(&play.run).len(), count);
    let saved = last_of(&play.run.hub, KEY)["train_jobs"].clone();
    play.done.remove(&later.env.id);
    play.answer().await?;

    let mut play = play.restarted().await?;
    assert!(!play.step(|_| false).await?);
    let sent = requests(&play.run);
    assert_eq!(sent.len(), count + 1);
    assert!(saved.as_object().unwrap().contains_key(&sent[count].env.id));
    let under_way = |hub: &MemoryHub| holds(hub, 34, "waiting for the work under way: 1 extra");
    play.run.until(under_way).await?;
    let said = health(&play.run.fleet).await?;
    assert!(!said.contains("waits for a person"), "{said}");

    let waits = |hub: &MemoryHub| holds(hub, 34, "waits for a person: 1 extra builds");
    assert!(play.step(waits).await?);
    assert_eq!(requests(&play.run).len(), count + 1);
    assert!(play.back().is_empty());
    play.stop().await
}

/// An earlier lander saved the search and no count, and ended before its first probe. That
/// probe is extra like any other, so it is the last one here.
#[tokio::test]
async fn a_search_that_an_earlier_lander_began_costs_from_its_first_probe() -> Result<()> {
    let red: Rule = |prs, _| prs.contains(&37);
    let mut play = whole_stack_of(&FILES[..4], Work::TestsFail, 1, red).await?;
    play.answer().await?;
    {
        let look = pin!(play.run.until(|_| false));
        let begun = |hub: &MemoryHub| last_of(hub, KEY)["train_gate"]["search"].is_object();
        held_at(&play.run.hub, look, &format!("wrote:{KEY}"), begun).await;
    }
    let count = requests(&play.run).len();
    edit(&play.run.fleet, |raw| {
        assert!(raw["train_jobs"].as_object().unwrap().is_empty());
        raw.as_object_mut().unwrap().remove("train_red").unwrap();
    })
    .await?;
    let mut play = play.restarted().await?;
    assert!(!play.step(|_| false).await?);
    assert_eq!(requests(&play.run).len(), count + 1);
    let waits = |hub: &MemoryHub| holds(hub, 34, "waits for a person: 1 extra builds");
    assert!(play.step(waits).await?);
    assert_eq!(requests(&play.run).len(), count + 1);
    assert!(play.back().is_empty());
    play.stop().await
}

/// The reply of the last repeat denies its build, and a drop ends that gate before anything
/// looks at it. What it cost is known all the same, so the next gate has no repeat left.
#[tokio::test]
async fn a_repeat_with_a_damaged_reply_counts_also_after_a_drop() -> Result<()> {
    let red: Rule = |_, unit| unit == "next";
    let mut play = stack_of(&UNITS, Work::NotRun, 1, red).await?;
    assert!(!play.step(|_| false).await?);
    let id = requests(&play.run).pop().unwrap().env.id;
    play.answer().await?;
    let again = play.run.fleet.clock.now();
    edit(&play.run.fleet, |raw| {
        raw["train_answers"][&id][1] = json!({"Late":{"again":again}});
    })
    .await?;
    let mut play = play.restarted().await?;
    stack::leaves(&play.run, 36).await?;
    assert!(!play.step(|_| false).await?);
    assert_eq!(last_of(&play.run.hub, KEY)["train_red"]["builds"], 1);
    let asked = requests(&play.run).len();
    assert_eq!(asked, 6);
    let waits = |hub: &MemoryHub| holds(hub, 34, "waits for a person: 1 extra builds");
    assert!(play.step(waits).await?);
    assert_eq!(requests(&play.run).len(), asked);
    play.stop().await
}

/// The refusal is decided and nothing of it is written yet, and the operator drops its ask.
/// The visit is kept out all the same.
#[tokio::test]
async fn a_drop_of_a_decided_refusal_keeps_its_visit_out() -> Result<()> {
    let red: Rule = |prs, unit| unit == "next" && prs.contains(&35);
    let mut play = stack_of(&UNITS, Work::BuildFails, 24, red).await?;
    for _ in 0..2 {
        assert!(!play.step(|_| false).await?);
    }
    play.answer().await?;
    {
        let look = pin!(play.run.until(|_| false));
        let decided = |hub: &MemoryHub| last_of(hub, KEY)["refusal"].is_object();
        held_at(&play.run.hub, look, &format!("wrote:{KEY}"), decided).await;
    }
    let decided = last_of(&play.run.hub, KEY)["refusal"].clone();
    let aside = decided["aside"]["key"].as_str().unwrap();
    assert!(!play.run.hub.writes().iter().any(|w| w.name == aside));
    let play = play.restarted().await?;
    stack::leaves(&play.run, 35).await?;
    assert!(play.back().is_empty());
    assert!(play.run.hub.writes().iter().any(|w| w.name == aside));

    let head = play.run.fleet.on("refs/pull/35/head").await?;
    let mut ask = play.run.fleet.landing_of("land-35-again", 35, &head);
    ask.about.as_mut().unwrap().issue = Some(13);
    let reply = play.run.fleet.ask("operator", ask).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    let play = play.lands(&[34, 36]).await?;
    // The new ask is judged by itself, and can still wait when the others have landed.
    play.run
        .until(|hub| !stated(hub, REFUSED).is_empty())
        .await?;
    idle(&play.run).await;
    let back = play.back();
    assert_eq!(back.iter().map(|(pr, _)| *pr).collect::<Vec<_>>(), [35]);
    // In the words of the decision, which the new ask did not replace.
    assert_eq!(back[0].1, decided["body"]["line"]);
    let kept = play.run.fleet.hub("lander").doc_get(aside).await?.unwrap();
    assert_eq!(kept.value, decided["aside"]["row"]);
    let again = stated(&play.run.hub, REFUSED).pop().unwrap().body;
    assert_eq!(again["request"], "land-35-again");
    assert_eq!(play.run.fleet.asks().await?, json!([]));
    let asked = play.asked().await?;
    let probes = [
        row_of(&["next"], &[34, 35]),
        row_of(&["demo"], &[34]),
        row_of(&["demo", "builder"], &[34, 36]),
    ];
    assert_eq!(asked[1..], probes);
    play.stop().await
}

/// A probe that is itself at fault is not repeated, and nothing narrows on it. Line 5 and the
/// health check say so, also with builds left.
#[tokio::test]
async fn a_probe_at_fault_is_named_to_a_person() -> Result<()> {
    let red: Rule = |prs, unit| unit == "next" && prs.contains(&35);
    let mut play = stack_of(&UNITS, Work::BuildFails, 24, red).await?;
    assert!(!play.step(|_| false).await?);
    let probe = requests(&play.run).pop().unwrap();
    let mut event: Value = serde_json::from_str(include_str!(
        "../../../../../../contracts/builder/evt.builder.not_run.v1.examples/ok/ended.json"
    ))?;
    let body = &mut event["body"];
    for key in ["id", "repo", "head", "unit"] {
        body[key] = probe.body[key].clone();
    }
    body["not_run_cause"] = json!("invalid-request");
    body["reason"] = json!("no such recipe");
    let event = Draft::new("evt.builder.not_run", body.take()).id("at-fault");
    let builder = play.run.fleet.hub("builder");
    let key = format!("doc.builder.build.{}", probe.body["id"].as_str().unwrap());
    let mut doc = builder.doc_get(&key).await?.unwrap();
    doc.value["status"] = json!("not-run");
    builder.doc_update(&key, doc.value, doc.revision).await?;
    builder
        .publish(event.about(probe.env.about.clone().unwrap()))
        .await?;
    caught_up(&play.run).await?;
    play.done.insert(probe.env.id.clone());
    let waits = |hub: &MemoryHub| holds(hub, 34, "no such recipe");
    assert!(play.step(waits).await?);
    let said = health(&play.run.fleet).await?;
    assert!(
        said.contains("the train waits for a person: next linux-x86_64"),
        "{said}"
    );
    assert_eq!(requests(&play.run).len(), 4);
    assert!(play.back().is_empty());

    stack::leaves(&play.run, 35).await?;
    play.restarted().await?.lands(&[34, 36]).await?.stop().await
}

/// The label `hold` on this pull request, as the operator puts it.
async fn is_held(play: &Play, pr: u64) -> Result<()> {
    is_labelled(play, pr, &["tier-2", "hold"]).await
}

async fn is_labelled(play: &Play, pr: u64, names: &[&str]) -> Result<()> {
    let fleet = &play.run.fleet;
    let id = format!("{}-{pr}", names.join("-"));
    let on = pull_labelled(&fleet.facts().await?, &id, names);
    let head = fleet.on(&format!("refs/pull/{pr}/head")).await?;
    let on = for_other(&[on], &fleet.rig.staged.head, &head, pr - 34);
    fleet.publish(&on).await
}

/// Whether the lander gave this work up.
async fn is_given_up(play: &Play, job: &Message) -> Result<bool> {
    let key = format!("doc.lander.cancel.{}", job.body["id"].as_str().unwrap());
    Ok(play.run.fleet.hub("lander").doc_get(&key).await?.is_some())
}

fn waited_for_a_gate(play: &Play) -> bool {
    (34..38).any(|pr| {
        let all = told(&play.run.hub, pr);
        all.iter().any(|m| row(m, 5).1.contains("earlier gate"))
    })
}

const FOUR: [&str; 4] = ["src/a", "src/b", "src/c", "src/d"];

/// #7313: the ask stays under a hold, and is gone after a drop. The probe never ends here, and
/// the builder does not answer that it is to stop.
#[tokio::test]
async fn a_search_that_a_member_left_is_given_up_and_the_rest_has_its_gate_at_once() -> Result<()> {
    for held in [true, false] {
        let red: Rule = |prs, _| prs.contains(&35);
        let mut play = whole_stack_of(&FOUR, Work::BuildFails, 24, red).await?;
        assert!(!play.step(|_| false).await?);
        let before = requests(&play.run);
        let probe = before.last().unwrap().clone();
        assert_eq!(play.members(&probe).await?, BTreeSet::from([34, 35]));
        assert!(!is_given_up(&play, &probe).await?);

        play.done.insert(probe.env.id.clone());
        let builder = play.run.fleet.hub("builder");
        builder.doc_create(MUTE, json!({})).await?;
        match held {
            true => is_held(&play, 35).await?,
            false => stack::leaves(&play.run, 35).await?,
        }
        play.run
            .until(|hub| gates(hub).len() == before.len() + 2)
            .await?;
        let rest = row_of(&["repository", "repository"], &[34, 36, 37]);
        assert_eq!(play.asked().await?.pop().unwrap(), rest, "{held}");
        assert!(is_given_up(&play, &probe).await?);
        let play = play.lands(&[34, 36, 37]).await?;
        assert!(!waited_for_a_gate(&play) && play.back().is_empty());
        play.stop().await?;
    }
    Ok(())
}

/// hgl-ai#8493: one platform fails, and the builder of the other is stopped. The search and the
/// landing go on, and that builder is asked again once it is back, here by another lander.
#[tokio::test]
async fn a_landing_goes_on_while_a_stopped_builder_answers_no_cancellation() -> Result<()> {
    let red: Rule = |prs, _| prs.contains(&35);
    let mut play = whole_stack_of(&FOUR[..3], Work::BuildFails, 24, red).await?;
    let silent = requests(&play.run).pop().unwrap();
    play.done.insert(silent.env.id.clone());
    let builder = play.run.fleet.hub("builder");
    let mute = builder.doc_create(MUTE, json!({})).await?;
    let id = &silent.body["id"];
    let key = format!("doc.builder.build.{}", id.as_str().unwrap());
    let mut doc = builder.doc_get(&key).await?.unwrap();
    for field in ["repo", "head", "purpose"] {
        doc.value[field] = silent.body[field].clone();
    }
    doc.value["host"] = json!("build-a");
    builder.doc_update(&key, doc.value, doc.revision).await?;
    let play = play.lands(&[34, 36]).await?;
    assert!(is_given_up(&play, &silent).await?);
    let doc = builder.doc_get(&key).await?.unwrap();
    assert!(matches!(
        doc.value["status"].as_str(),
        Some("queued" | "running")
    ));

    builder.doc_delete(MUTE, mute).await?;
    let of = |hub: &MemoryHub| {
        let all = stated(hub, "req.builder.cancel");
        all.iter().filter(|m| m.body["id"] == *id).count()
    };
    let before = of(&play.run.hub);
    assert!(before > 0);
    let sign = json!({"unit":"builder","host":"build-a"});
    builder
        .doc_create("doc.builder.alive.build-a", sign)
        .await?;
    play.run.until(|hub| of(hub) > before).await?;
    play.stop().await
}

/// The red tip is below the one that left, so the search is still of use.
#[tokio::test]
async fn a_search_goes_on_when_a_member_above_its_red_tip_leaves() -> Result<()> {
    let red: Rule = |prs, _| prs.contains(&35);
    let mut play = whole_stack_of(&FOUR, Work::BuildFails, 24, red).await?;
    for _ in 0..2 {
        assert!(!play.step(|_| false).await?);
    }
    let before = play.asked().await?;
    let probe = requests(&play.run).pop().unwrap();
    assert_eq!(before.last().unwrap().1, [34]);
    is_held(&play, 37).await?;
    let three = |hub: &MemoryHub| {
        let gate = &last_of(hub, KEY)["train_gate"];
        gate["members"].as_array().is_some_and(|m| m.len() == 3)
    };
    play.run.until(three).await?;
    let mut play = play.restarted().await?;
    idle(&play.run).await;
    assert_eq!(play.asked().await?, before);
    assert!(!is_given_up(&play, &probe).await?);
    assert!(!play.step(|_| false).await?);
    let back: Vec<_> = play.back().into_iter().map(|(pr, _)| pr).collect();
    assert_eq!(back, [35]);
    play.lands(&[34, 36]).await?.stop().await
}

/// What the probe builds is all that is left, so its work is a part of the new gate.
#[tokio::test]
async fn a_probe_of_all_that_is_left_is_kept_for_the_new_gate() -> Result<()> {
    let red: Rule = |prs, _| prs.contains(&35);
    for units in [false, true] {
        let mut play = match units {
            true => stack_of(&UNITS[..2], Work::BuildFails, 24, red).await?,
            false => whole_stack_of(&FOUR[..2], Work::BuildFails, 24, red).await?,
        };
        assert!(!play.step(|_| false).await?);
        let before = requests(&play.run);
        let probe = before.last().unwrap().clone();
        assert_eq!(play.members(&probe).await?, BTreeSet::from([34]));
        stack::leaves(&play.run, 35).await?;
        let whole = |hub: &MemoryHub| {
            let gate = &last_of(hub, KEY)["train_gate"];
            gate["members"].as_array().is_some_and(|m| m.len() == 1) && gate["search"].is_null()
        };
        play.run.until(whole).await?;
        let mut play = play.restarted().await?;
        idle(&play.run).await;
        let after = requests(&play.run);
        // The other platform, which the probe did not have.
        assert_eq!(after.len(), before.len() + usize::from(!units), "{units}");
        for job in &after[before.len()..] {
            assert_eq!(job.body["head"], probe.body["head"]);
            assert_ne!(job.body["platform"], probe.body["platform"]);
        }
        assert!(!is_given_up(&play, &probe).await?);
        assert!(play.step(|hub| landings(hub) == [34]).await?);
        assert_eq!(requests(&play.run).len(), after.len());
        play.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_search_goes_on_when_a_member_joins_behind_it() -> Result<()> {
    let red: Rule = |prs, unit| unit == "next" && prs.contains(&35);
    let files = [UNITS[0], UNITS[1], UNITS[2], "units/demo/src/b"];
    let (mut play, later) = stack_with_waiting(&files, 3, Work::BuildFails, 24, red).await?;
    assert!(!play.step(|_| false).await?);
    let before = requests(&play.run);
    let gate = last_of(&play.run.hub, KEY)["train_gate"].clone();
    assert!(gate["search"].is_object());
    for ask in later {
        accepted(&play.run, ask).await?;
    }
    play.run.until(|hub| !told(hub, 37).is_empty()).await?;
    idle(&play.run).await;
    assert_eq!(last_of(&play.run.hub, KEY)["train_gate"], gate);
    assert_eq!(requests(&play.run).len(), before.len());
    assert!(!is_given_up(&play, before.last().unwrap()).await?);
    play.stop().await
}

/// Nothing replaces the search, and it does not come back with its stopped probe.
#[tokio::test]
async fn a_search_whose_members_are_all_held_ends_without_a_replacement() -> Result<()> {
    let red: Rule = |prs, _| prs.contains(&35);
    let mut play = whole_stack_of(&FOUR[..2], Work::BuildFails, 24, red).await?;
    assert!(!play.step(|_| false).await?);
    let before = requests(&play.run);
    let probe = before.last().unwrap().clone();
    let gone = |hub: &MemoryHub| last_of(hub, KEY)["train_gate"].is_null();
    assert!(!gone(&play.run.hub));
    // Its record is lost to the lander: accepted, and not written yet.
    let builder = play.run.fleet.hub("builder");
    let key = format!("doc.builder.build.{}", probe.body["id"].as_str().unwrap());
    let doc = builder.doc_get(&key).await?.unwrap();
    builder.doc_delete(&key, doc.revision).await?;
    for pr in [34, 35] {
        is_held(&play, pr).await?;
    }
    play.run.until(gone).await?;
    assert!(is_given_up(&play, &probe).await?);
    assert_eq!(requests(&play.run).len(), before.len());
    play.stop().await
}

const LATER: &str = "no new gate under the label later";

/// The label `later` only delays a start here.
fn delays_a_start(run: &Run) -> Result<()> {
    let file = run.fleet.dir.path().join("host.toml");
    let text = std::fs::read_to_string(&file)?;
    let list = "[lander]\nwait_labels=['later']\n";
    Ok(std::fs::write(file, text.replacen("[lander]\n", list, 1))?)
}

/// Two with units under their gate.
async fn pair_with_a_wait_label() -> Result<Play> {
    let play = stack_of(&UNITS[..2], Work::Pass, 24, |_, _| false).await?;
    delays_a_start(&play.run)?;
    Ok(play)
}

/// Only the event of the label. The forge's document still has those from before.
async fn is_told(play: &Play, pr: u64, label: &str) -> Result<()> {
    let fleet = &play.run.fleet;
    let on = pull_labelled(&fleet.facts().await?, "told", &["tier-2", label]);
    let head = fleet.on(&format!("refs/pull/{pr}/head")).await?;
    for m in for_other(&[on], &fleet.rig.staged.head, &head, pr - 34) {
        fleet.hub("forge").publish(jetstream::draft(&m)).await?;
    }
    Ok(())
}

async fn is_read(play: &Play, pr: u64) -> Result<()> {
    let head = play.run.fleet.on(&format!("refs/pull/{pr}/head")).await?;
    play.run.fleet.adaptor.refresh(pr, &head, None).await?;
    Ok(())
}

/// The members of the gate that is saved.
fn saved(hub: &MemoryHub) -> Vec<u64> {
    let doc = last_of(hub, KEY);
    let members = doc["train_gate"]["members"].as_array();
    let pr = |m: &Value| m["staged"]["pr"].as_u64().unwrap();
    members.into_iter().flatten().map(pr).collect()
}

/// #8492: the label comes after the last build and test, and before the look at them.
#[tokio::test]
async fn a_passed_group_lands_though_a_member_may_start_no_gate_any_more() -> Result<()> {
    let mut play = pair_with_a_wait_label().await?;
    let before = requests(&play.run).len();
    play.answer().await?;
    is_labelled(&play, 35, &["tier-2", "later"]).await?;
    let play = play.lands(&[34, 35]).await?;
    assert_eq!(requests(&play.run).len(), before);
    play.stop().await
}

#[tokio::test]
async fn a_hold_after_the_last_test_still_keeps_a_passed_group_from_landing() -> Result<()> {
    let mut play = pair_with_a_wait_label().await?;
    play.answer().await?;
    is_held(&play, 35).await?;
    play.run.until(|hub| saved(hub) == [34]).await?;
    assert!(pushes(&play.run).is_empty());
    play.lands(&[34]).await?.stop().await
}

/// The group falls apart by the hold, so what is left needs a new gate, and that one waits.
#[tokio::test]
async fn a_wait_label_counts_again_once_the_group_needs_another_gate() -> Result<()> {
    let mut play = pair_with_a_wait_label().await?;
    let before = requests(&play.run).len();
    is_labelled(&play, 35, &["tier-2", "later"]).await?;
    is_held(&play, 34).await?;
    play.answer().await?;
    let waits = |hub: &MemoryHub| {
        let last = told(hub, 35).pop();
        saved(hub).is_empty() && last.is_some_and(|m| row(&m, 7) == ("fails", LATER))
    };
    play.run.until(waits).await?;
    idle(&play.run).await;
    assert_eq!(requests(&play.run).len(), before);
    assert!(pushes(&play.run).is_empty());
    play.stop().await
}

/// Line 5 says that the finished gate waits for the forge.
fn stays(hub: &MemoryHub, pr: u64) -> bool {
    let last = told(hub, pr).pop();
    last.is_some_and(|m| row(&m, 5).1.contains("stays while the forge reads"))
}

/// The event comes first, and the forge reads the labels later. The finished gate stays until
/// then. A hold that is read ends it, and so does a forge that reads nothing in time.
async fn stays_for_the_forge(label: &str, flow: bool, reads: bool) -> Result<()> {
    // The played forge takes no units under landing rules.
    let mut play = match flow {
        true => whole_stack_of(&FOUR[..2], Work::Pass, 24, |_, _| false).await?,
        false => stack_of(&UNITS[..2], Work::Pass, 24, |_, _| false).await?,
    };
    delays_a_start(&play.run)?;
    // The clock of the tests moves on by this wait alone.
    play.run.fleet.figures(&format!(
        "risk_seconds={}\nretry_seconds={RETRY}\nlease_seconds={}",
        2 * RETRY,
        3 * RETRY
    ))?;
    if flow {
        super::flow::flow_needs(&play.run, &["tested", "no-hold"]).await?;
        idle(&play.run).await;
    }
    let before = requests(&play.run).len();
    play.answer().await?;
    is_told(&play, 35, label).await?;
    // The one that is unread says so too.
    play.run
        .until(|hub| stays(hub, 34) && stays(hub, 35))
        .await?;
    assert_eq!(saved(&play.run.hub), [34, 35]);
    assert!(pushes(&play.run).is_empty());
    if reads {
        is_read(&play, 35).await?;
    }
    if reads && label == "later" {
        play.run.until(|hub| landings(hub) == [34, 35]).await?;
        assert_eq!(requests(&play.run).len(), before);
        return play.stop().await;
    }
    play.run.until(|hub| saved(hub) == [34]).await?;
    assert!(pushes(&play.run).is_empty());
    play.stop().await
}

#[tokio::test]
async fn a_passed_group_waits_for_the_forge_to_read_a_label_that_it_told_of() -> Result<()> {
    stays_for_the_forge("later", false, true).await
}

/// Where the labels are unread, nothing tells what it has to prove either.
#[tokio::test]
async fn a_passed_group_waits_for_the_forge_under_landing_rules_too() -> Result<()> {
    stays_for_the_forge("later", true, true).await
}

#[tokio::test]
async fn a_passed_group_ends_by_a_hold_once_read_or_when_nothing_is_read_in_time() -> Result<()> {
    stays_for_the_forge("hold", false, true).await?;
    stays_for_the_forge("later", false, false).await
}

/// The label of the first is read, and that of the second between two looks.
#[tokio::test]
async fn a_passed_group_stays_whole_when_two_labels_come_and_one_is_read_later() -> Result<()> {
    let mut play = pair_with_a_wait_label().await?;
    let before = requests(&play.run).len();
    play.answer().await?;
    is_labelled(&play, 34, &["tier-2", "later"]).await?;
    is_told(&play, 35, "later").await?;
    caught_up(&play.run).await?;
    play.run.lander.exercise_round("demo").await?;
    assert_eq!(saved(&play.run.hub), [34, 35]);
    is_read(&play, 35).await?;
    play.run
        .until(|hub| landings(hub) == [34, 35] || saved(hub).len() < 2)
        .await?;
    assert_eq!(landings(&play.run.hub), [34, 35]);
    assert_eq!(requests(&play.run).len(), before);
    play.stop().await
}

#[tokio::test]
async fn the_only_member_of_a_gate_says_that_it_waits_for_the_forge() -> Result<()> {
    let mut play = stack_of(&UNITS[..1], Work::Pass, 24, |_, _| false).await?;
    delays_a_start(&play.run)?;
    play.answer().await?;
    is_told(&play, 34, "later").await?;
    play.run.until(|hub| stays(hub, 34)).await?;
    assert_eq!(saved(&play.run.hub), [34]);
    is_read(&play, 34).await?;
    play.run.until(|hub| landings(hub) == [34]).await?;
    play.stop().await
}

/// The label comes once the look has read #35, and before the gate of the same members on
/// another platform is saved.
#[tokio::test]
async fn a_wait_label_since_the_look_counts_for_a_gate_on_other_platforms() -> Result<()> {
    let mut play = whole_stack_of(&FOUR[..3], Work::Pass, 24, |_, _| false).await?;
    delays_a_start(&play.run)?;
    play.run.fleet.figures(&format!(
        "train_reads=1\nretry_seconds={RETRY}\nlease_seconds={}",
        3 * RETRY
    ))?;
    let before = requests(&play.run).len();
    one_platform(&play)?;
    play.answer().await?;
    caught_up(&play.run).await?;
    let lander = play.run.lander.clone();
    let hub = play.run.hub.clone();
    let mut round = Box::pin(async move { lander.exercise_round("demo").await });
    let last = held_at(&hub, round.as_mut(), "get:doc.forge.risk.demo.36", |_| true).await;
    is_labelled(&play, 35, &["tier-2", "later"]).await?;
    last.open();
    round.await?;
    play.run.until(|hub| gates(hub).len() > before).await?;
    assert_eq!(saved(&hub), [34, 36]);
    for job in &requests(&play.run)[before..] {
        assert_eq!(play.members(job).await?, BTreeSet::from([34, 36]));
    }
    play.stop().await
}

/// A probe that passed counts no more, so the group starts again from its whole gate.
#[tokio::test]
async fn a_wait_label_counts_again_once_the_search_is_stale() -> Result<()> {
    let red: Rule = |prs, _| prs.contains(&37);
    let mut play = whole_stack_of(&FOUR, Work::BuildFails, 24, red).await?;
    delays_a_start(&play.run)?;
    let passed = |hub: &MemoryHub| {
        let gate = last_of(hub, KEY)["train_gate"].clone();
        gate["search"]["passed"]
            .as_object()
            .map(|all| all.keys().cloned().collect::<Vec<_>>())
            .unwrap_or_default()
    };
    while passed(&play.run.hub).is_empty() {
        assert!(!play.step(|_| false).await?);
    }
    let before = requests(&play.run).len();
    for key in passed(&play.run.hub) {
        let hub = play.run.fleet.hub(key.split('.').nth(1).unwrap());
        let mut doc = hub.doc_get(&key).await?.unwrap();
        doc.value["replaced"] = json!({"by":"20261220-070100-ab0009"});
        hub.doc_update(&key, doc.value, doc.revision).await?;
    }
    is_labelled(&play, 36, &["tier-2", "later"]).await?;
    play.answer().await?;
    play.run.until(|hub| gates(hub).len() > before).await?;
    assert_eq!(saved(&play.run.hub), [34, 35, 37]);
    for job in &requests(&play.run)[before..] {
        assert!(!play.members(job).await?.contains(&36));
    }
    play.stop().await
}

fn one_platform(play: &Play) -> Result<()> {
    let rows = "tiers.2.review_receipt=false\n\
                [github.gate.demo.units.repository]\nverdicts=['linux-x86_64']\n";
    Fleet::rows(play.run.fleet.dir.path(), rows)
}

/// The platforms of a repository without units are of the gate and not of its members.
#[tokio::test]
async fn a_wait_label_counts_again_once_the_gate_has_other_platforms() -> Result<()> {
    let mut play = whole_stack_of(&FOUR[..2], Work::Pass, 24, |_, _| false).await?;
    delays_a_start(&play.run)?;
    let before = requests(&play.run).len();
    is_labelled(&play, 35, &["tier-2", "later"]).await?;
    one_platform(&play)?;
    play.answer().await?;
    play.run
        .until(|hub| saved(hub) == [34] && gates(hub).len() > before)
        .await?;
    for job in &requests(&play.run)[before..] {
        assert_eq!(play.members(job).await?, BTreeSet::from([34]));
    }
    assert!(pushes(&play.run).is_empty());
    play.stop().await
}

/// #34 is held, and the work of the gate ends, after the look at the gate and before the one
/// at the later asks of the same round.
#[tokio::test]
async fn the_look_at_later_asks_saves_no_new_gate_under_a_wait_label() -> Result<()> {
    let (mut play, later) = stack_with_waiting(&UNITS, 2, Work::Pass, 24, |_, _| false).await?;
    delays_a_start(&play.run)?;
    let before = requests(&play.run).len();
    is_labelled(&play, 35, &["tier-2", "later"]).await?;
    for ask in later {
        accepted(&play.run, ask).await?;
    }
    caught_up(&play.run).await?;
    let lander = play.run.lander.clone();
    let hub = play.run.hub.clone();
    let mut round = Box::pin(async move { lander.exercise_round("demo").await });
    // The look at the gate does not read the third.
    let between = held_at(&hub, round.as_mut(), "get:doc.forge.risk.demo.36", |_| true).await;
    play.answer().await?;
    is_held(&play, 34).await?;
    caught_up(&play.run).await?;
    between.open();
    round.await?;
    assert_ne!(saved(&hub), [35]);
    play.run
        .until(|hub| gates(hub).len() > before || saved(hub) == [36])
        .await?;
    for job in &requests(&play.run)[before..] {
        assert_eq!(play.members(job).await?, BTreeSet::from([36]));
    }
    play.stop().await
}

/// #8492: one that needs no tests starts no gate, so the label does not hold it. It is in no
/// group that needs one.
#[tokio::test]
async fn a_change_without_tests_lands_under_a_wait_label_and_in_no_tested_group() -> Result<()> {
    for (free, first) in [(34, vec![34]), (35, vec![34, 35])] {
        let (run, _) = repository(&FOUR[..2], 2).await?;
        enable(&run, 16, 4)?;
        super::flow::flow_needs(&run, &["tested", "no-hold"]).await?;
        super::flow::waive_test_need(&run, free).await?;
        delays_a_start(&run)?;
        let mut play = Play {
            base: run.fleet.on(MAIN).await?,
            run,
            work: Work::Pass,
            pass: PASS,
            mark: 5,
            red: |_, _| false,
            done: BTreeSet::new(),
        };
        is_labelled(&play, free, &["tier-2", "later"]).await?;
        play.run.until(|hub| !gates(hub).is_empty()).await?;
        // It is before the gate, or behind it.
        let landed = if free == 34 { vec![34] } else { vec![] };
        assert_eq!(landings(&play.run.hub), landed);
        for job in requests(&play.run) {
            assert_eq!(play.members(&job).await?, BTreeSet::from([69 - free]));
        }
        let asked = requests(&play.run).len();
        play.answer().await?;
        play.run.until(|hub| landings(hub).len() == 2).await?;
        assert_eq!(requests(&play.run).len(), asked);
        assert_eq!(landings(&play.run.hub)[..first.len()], first);
        play.stop().await?;
    }
    Ok(())
}
