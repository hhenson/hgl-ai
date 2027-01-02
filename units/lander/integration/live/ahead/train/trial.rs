//! A repository with units goes on trains and off them again (#6506, part 14): the service
//! loop of the lander, its settings files, real Git, and played forge, builder and tester.
//! The builder takes the tree from the request alone. The forge keeps its own list.
use super::super::super::follow::moved;
use super::super::super::queue_renew::{held_at, last_of};
use super::super::super::saved;
use super::live::{ROSTER, enable, idle, saved_tip};
use super::units::{FILES, asked_for};
use super::*;
use std::collections::BTreeSet;

/// The lander with the first `count` of six changes asked for, and the asks for the rest.
/// Builds end by [pass] alone.
pub(super) async fn trial(count: usize) -> Result<(Run, Vec<Draft>)> {
    let rig = rig_with(&CHECKS, &[(FILES[0], "2\n")]).await?;
    let set = set_up(rig, Work::Queued, 6).await?;
    let (run, later) = split_asks(set, &FILES, "", count, None).await?;
    caught_up(&run).await?;
    Ok((run, later))
}

/// The forge's `unit_train_repositories`, with this repository or empty.
pub(super) fn forge_list(run: &Run, on: bool) -> Result<()> {
    let hooks = run.fleet.rig.primary.path().join("hooks");
    Ok(std::fs::write(
        hooks.join("unit-trains"),
        if on { "on" } else { "off" },
    )?)
}

/// The lander's `train_repositories`, likewise.
fn lander_list(run: &Run, on: bool) -> Result<()> {
    enable(run, 16, 4)?;
    if on {
        return Ok(());
    }
    let file = run.fleet.dir.path().join("host.toml");
    let text = std::fs::read_to_string(&file)?;
    Ok(std::fs::write(
        file,
        text.replace("train_repositories=['demo']\n", ""),
    )?)
}

async fn on_trains(count: usize) -> Result<(Run, Vec<Draft>)> {
    let (run, later) = trial(count).await?;
    forge_list(&run, true)?;
    lander_list(&run, true)?;
    idle(&run).await;
    Ok((run, later))
}

/// Build and test each request as it stands: the merge of its two commits.
pub(super) async fn pass(run: &Run, jobs: &[Message]) -> Result<()> {
    for job in jobs {
        let [base, head] = ["base", "head"].map(|key| job.body[key].as_str().unwrap());
        let tree = run.fleet.rig.primary.merge_tree(base, head).await?.unwrap();
        answer_jobs(run, std::slice::from_ref(job), &tree, Work::Pass).await?;
    }
    Ok(())
}

/// What the builder was asked for. One sent again under its own ID is the same request.
pub(super) fn requests(run: &Run) -> Vec<Message> {
    let mut seen = BTreeSet::new();
    let mut all = stated(&run.hub, GATE);
    all.retain(|m| seen.insert(m.env.id.clone()));
    all
}

pub(super) async fn accepted(run: &Run, ask: Draft) -> Result<()> {
    let reply = run.fleet.ask("coordinator", ask).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    Ok(())
}

/// Nothing is pushed, and `main` is where somebody else left it.
async fn nothing_landed(run: &Run, main: &str) -> Result<()> {
    assert!(landings(&run.hub).is_empty());
    assert_eq!(run.fleet.on(MAIN).await?, main);
    Ok(())
}

/// From `base` on, `main` has the merges of these alone, in this order.
pub(super) async fn in_order(run: &Run, base: &str, prs: &[u64]) -> Result<()> {
    let ws = &run.fleet.rig.primary;
    let mut at = run.fleet.on(MAIN).await?;
    for pr in prs.iter().rev() {
        let head = run.fleet.on(&format!("refs/pull/{pr}/head")).await?;
        let parents = ws.parents_of(&at).await?;
        assert_eq!(parents[1..], [head], "#{pr}");
        at = parents[0].clone();
    }
    assert_eq!(at, base);
    Ok(())
}

/// Each unit of this gate was built and tested at the commit and the tree of `main`.
pub(super) async fn main_is_built(run: &Run, jobs: &[Message]) -> Result<()> {
    let main = run.fleet.on(MAIN).await?;
    let tree = run.fleet.rig.primary.tree_of(&main).await?;
    let builds = stated(&run.hub, "evt.builder.built");
    let verdicts = stated(&run.hub, "evt.tester.verdict");
    assert!(!jobs.is_empty());
    for job in jobs {
        assert_eq!(job.body["head"], main);
        let of = |all: &[Message], key: &str| {
            let mut found = all.iter().filter(|m| m.body[key] == job.body["id"]);
            found.next_back().unwrap().body.clone()
        };
        let (build, verdict) = (of(&builds, "id"), of(&verdicts, "build"));
        assert_eq!(
            (&build["status"], &build["tree"]),
            (&json!("pass"), &json!(tree))
        );
        assert_eq!(
            (&verdict["word"], &verdict["tree"]),
            (&json!("pass"), &json!(tree))
        );
    }
    Ok(())
}

/// The version and the pull requests of each push that the forge was asked to take.
pub(super) fn pushes(run: &Run) -> Vec<(u64, Vec<u64>)> {
    let of = |mark: &Value| {
        let land = &mark["land"];
        let prs = match land["members"].as_array() {
            Some(members) => members.iter().map(|m| m["pr"].as_u64().unwrap()).collect(),
            None => vec![land["pr"].as_u64().unwrap()],
        };
        (mark["v"].as_u64().unwrap(), prs)
    };
    attempts(&run.fleet.rig.primary).iter().map(of).collect()
}

#[tokio::test]
async fn a_stack_grows_under_its_gate_and_the_next_gate_is_of_the_last_stack_alone() -> Result<()> {
    let (run, later) = on_trains(3).await?;
    let base = run.fleet.on(MAIN).await?;
    let first = saved_tip(&run).await?;
    let jobs = requests(&run);
    assert_eq!(asked_for(&jobs), ["demo", "next", "builder"]);
    for (i, ask) in later.into_iter().enumerate() {
        accepted(&run, ask).await?;
        caught_up(&run).await?;
        idle(&run).await;
        let status = told(&run.hub, 37 + i as u64).pop().unwrap();
        let place = format!("next train member {n} of {n} on ", n = i + 1);
        assert!(row(&status, 9).1.starts_with(&place), "{status:?}");
        assert_eq!(requests(&run).len(), 3);
    }
    pass(&run, &jobs[..1]).await?;
    let run = run.restarted().await?;
    idle(&run).await;
    nothing_landed(&run, &base).await?;
    assert_eq!(requests(&run).len(), 3);

    pass(&run, &jobs[1..]).await?;
    run.until(|hub| gates(hub).len() == 6).await?;
    assert_eq!(landings(&run.hub), [34, 35, 36]);
    in_order(&run, &base, &[34, 35, 36]).await?;
    main_is_built(&run, &jobs).await?;
    let next = requests(&run).split_off(3);
    assert_eq!(asked_for(&next), ["checks", "demo", "next"]);
    idle(&run).await;
    let last = saved_tip(&run).await?;
    assert_eq!(last.pr, 39);
    for job in &next {
        assert_eq!(job.body["head"], last.merge);
        assert_eq!(job.body["base"], first.merge);
    }

    pass(&run, &next).await?;
    run.until(|hub| landings(hub).len() == 6).await?;
    in_order(&run, &base, &[34, 35, 36, 37, 38, 39]).await?;
    main_is_built(&run, &next).await?;
    assert_eq!(pushes(&run), [(4, vec![34, 35, 36]), (4, vec![37, 38, 39])]);
    idle(&run).await;
    assert_eq!(gates(&run.hub).len(), 6);
    assert_eq!(run.fleet.asks().await?, json!([]));
    run.running.stop().await?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Upset {
    Main,
    Head,
    Closed,
}

pub(super) async fn upset(run: &Run, by: Upset) -> Result<()> {
    let ws = &run.fleet.rig.primary;
    let main = run.fleet.on(MAIN).await?;
    let (body, head) = match by {
        Upset::Main => {
            let main = with_text(ws, &main, "manual", "by hand\n").await?;
            return moved(&run.fleet, &main).await;
        }
        Upset::Head => {
            let old = run.fleet.on("refs/pull/35/head").await?;
            let head = with_text(ws, &old, FILES[1], "pushed again\n").await?;
            let name = "refs/pull/35/head";
            ws.run_checked(&["update-ref", name, &head], None, None)
                .await?;
            (
                json!({"kind":"pull-request-synchronized","push":1001}),
                head,
            )
        }
        Upset::Closed => {
            let head = run.fleet.on("refs/pull/35/head").await?;
            (json!({"kind":"pull-request-closed"}), head)
        }
    };
    let about = About {
        repo: Some("demo".into()),
        pr: Some(35),
        head: Some(head),
        ..Default::default()
    };
    let event = Draft::new("evt.forge.pr", body).about(about);
    run.fleet.hub("forge").publish(event).await?;
    caught_up(run).await
}

#[tokio::test]
async fn a_main_moved_by_hand_lands_nothing_unbuilt() -> Result<()> {
    built_again(Upset::Main, &[34, 35, 36], &["demo", "next", "builder"]).await
}

#[tokio::test]
async fn a_new_head_leaves_the_stack_and_lands_with_the_next() -> Result<()> {
    built_again(Upset::Head, &[34, 36], &["demo", "builder"]).await
}

#[tokio::test]
async fn a_closed_change_leaves_the_stack_and_the_others_land() -> Result<()> {
    built_again(Upset::Closed, &[34, 36], &["demo", "builder"]).await
}

/// The gate under way passes in each case, and is of no use any more. These are left. Only a
/// move of main waits for it: else its work has its stop, and holds nothing (#8493).
async fn built_again(by: Upset, prs: &[u64], units: &[&str]) -> Result<()> {
    let (run, _) = on_trains(3).await?;
    let old = requests(&run);
    upset(&run, by).await?;
    let main = run.fleet.on(MAIN).await?;
    let run = run.restarted().await?;
    caught_up(&run).await?;
    idle(&run).await;
    let more = if by == Upset::Main { 0 } else { units.len() };
    assert_eq!(gates(&run.hub).len(), 3 + more);
    pass(&run, &old).await?;
    run.until(|hub| gates(hub).len() > 3).await?;
    nothing_landed(&run, &main).await?;
    assert!(pushes(&run).is_empty());

    let run = run.restarted().await?;
    caught_up(&run).await?;
    idle(&run).await;
    let next = requests(&run).split_off(3);
    assert_eq!(asked_for(&next), units);
    assert!(next.iter().all(|job| job.body["base"] == main));
    pass(&run, &next).await?;
    run.until(|hub| landings(hub).len() == prs.len()).await?;
    in_order(&run, &main, prs).await?;
    main_is_built(&run, &next).await?;
    assert_eq!(pushes(&run), [(4, prs.to_vec())]);
    let ended = stated(&run.hub, REFUSED);
    assert_eq!(ended.len(), 3 - prs.len());
    assert!(ended.iter().all(|m| m.body["request"] == "land-35"));
    assert_eq!(run.fleet.asks().await?, json!([]));
    if by == Upset::Head {
        asked_again(&run).await?;
    }
    run.running.stop().await?;
    Ok(())
}

/// The new head of #35 with its own review and ask rides in the next train.
async fn asked_again(run: &Run) -> Result<()> {
    let base = run.fleet.on(MAIN).await?;
    let head = run.fleet.on("refs/pull/35/head").await?;
    let old = &run.fleet.rig.primary.parents_of(&head).await?[0];
    let facts = run.fleet.facts().await?;
    let mut facts = for_other(&facts, &run.fleet.rig.staged.head, &head, 1);
    for m in &mut facts {
        m.env.id += "-again";
        // The author's next turn goes on from the first head.
        if m.env.kind == "evt.bridge.turn" {
            m.body["id"] = json!("20261219T093000Z-host-a-impl-demo-13-1-2");
            m.body["start_head"] = json!(old);
        }
    }
    run.fleet.publish(&facts).await?;
    let mut ask = run.fleet.landing_of("land-35-again", 35, &head);
    ask.about.as_mut().unwrap().issue = Some(13);
    accepted(run, ask).await?;
    caught_up(run).await?;
    let before = requests(run).len();
    run.until(|hub| gates(hub).len() > before).await?;
    idle(run).await;
    let jobs = requests(run).split_off(before);
    assert_eq!(asked_for(&jobs), ["next"]);
    pass(run, &jobs).await?;
    run.until(|hub| landings(hub).len() == 3).await?;
    in_order(run, &base, &[35]).await?;
    main_is_built(run, &jobs).await
}

/// Stop after the mark is saved, before the lander's final EVT read.
/// The played receiver has no hub connection.
#[tokio::test]
async fn a_saved_train_checks_every_intervening_turn() -> Result<()> {
    #[derive(Clone, Copy)]
    enum Change {
        Others,
        Reviewer,
        Withdrawal,
        Missing,
        Malformed,
        Conflicting,
    }
    use Change::*;
    for (change, scoped) in [
        (Others, false),
        (Others, true),
        (Reviewer, false),
        (Reviewer, true),
        (Withdrawal, false),
        (Withdrawal, true),
        (Missing, false),
        (Malformed, false),
        (Conflicting, false),
    ] {
        let (run, _) = on_trains(3).await?;
        if scoped {
            run.fleet.scoped()?;
        }
        let mut label = 0;
        let base = run.fleet.on(MAIN).await?;
        pass(&run, &requests(&run)).await?;
        let result = {
            let look = run.lander.exercise_train("demo");
            tokio::pin!(look);
            let gate = held_at(&run.hub, look.as_mut(), &format!("wrote:{KEY}"), saved).await;
            let bridge = run.fleet.hub("bridge.host-a");
            let example = include_str!(
                "../../../../../../contracts/bridge/evt.bridge.turn.v2.examples/ok/started.json"
            );
            let event: Value = serde_json::from_str(example)?;
            if matches!(change, Others) {
                label = labelled(&run, 5000, &["tooling"]).await?;
            }
            for n in 0..200 {
                let middle = n == 100;
                let member = middle && matches!(change, Reviewer | Withdrawal);
                let issue = if member { 13 } else { 1000 + n };
                let mut body = event["body"].clone();
                for key in ["seat", "task", "target"] {
                    body[key]["issue"] = json!(issue);
                }
                body["id"] = json!(format!("20261219T083000Z-host-a-review-demo-{issue}-1-1"));
                body["seat"]["role"] = json!("review");
                body["role"] = json!("reviewer");
                body["can_write"] = json!(false);
                body["target"]["review"] = json!(true);
                body["notes"][0]["kind"] = json!("review");
                body["note"]["kind"] = json!("review");
                if middle && matches!(change, Conflicting) {
                    body["target"]["issue"] = json!(13);
                }
                if middle && matches!(change, Malformed) {
                    body["phase"] = json!("unknown");
                }
                let turn = Draft::new("evt.bridge.turn", body).v(2).about(About {
                    repo: Some("demo".into()),
                    issue: Some(issue),
                    ..Default::default()
                });
                let place = bridge.publish(turn).await?.place;
                if middle && matches!(change, Missing) {
                    run.hub.remove(&place);
                }
            }
            if matches!(change, Withdrawal) {
                // The turn itself must stop the attempt even before its
                // findings reach the judge.
                let mut finding = stated(&run.hub, "evt.roles.receipt")
                    .into_iter()
                    .find(|m| m.env.about.as_ref().and_then(|a| a.pr) == Some(35))
                    .expect("review of the middle member");
                finding.env.id = "withdraw-review".into();
                finding.body["receipt_checkout"]["request"] = json!(222);
                finding.body["verdict"] = json!("findings");
                finding.body["findings"] = json!([{"rule":"PC-10"}]);
                run.fleet.publish(&[finding]).await?;
            }
            gate.open();
            look.await
        };
        if matches!(change, Others) {
            assert!(result?);
            in_order(&run, &base, &[34, 35, 36]).await?;
            let marks = attempts(&run.fleet.rig.primary);
            assert_eq!(marks.len(), 1);
            // Apply the real receiver's strict turn comparison. Merely
            // accepting the turn in the lander leaves a stale mark.
            let last = stated(&run.hub, "evt.bridge.turn").pop().unwrap().place.seq;
            let bounds = marks[0]["land"]["evidence"]["hub"].as_array().unwrap();
            let turn = bounds
                .iter()
                .find(|b| b["subject"] == "evt.bridge.turn")
                .unwrap();
            assert_eq!(turn["stream"], "EVT");
            assert!(turn["after"].as_u64().unwrap() >= last);
            // The strict receiver checks every subject. The scoped receiver
            // judges a later label against the members' risk records.
            let issues = bounds
                .iter()
                .find(|b| b["subject"] == "evt.forge.issue")
                .unwrap();
            let land = &marks[0]["land"];
            if scoped {
                assert!(issues["after"].as_u64().unwrap() < label);
                assert_eq!(
                    (&marks[0]["v"], &land["mode"]),
                    (&json!(7), &json!("units"))
                );
                assert_eq!(land["repo"], "demo");
                let members = land["members"].as_array().unwrap().iter();
                let tasks: Vec<_> = members.map(|m| m["issue"].as_u64().unwrap()).collect();
                assert_eq!(tasks, [12, 13, 14]);
            } else {
                assert_eq!(issues["after"], turn["after"]);
                assert!(issues["after"].as_u64().unwrap() >= label);
                assert_eq!(marks[0]["v"], 4);
                assert!(land.get("repo").is_none() && land.get("mode").is_none());
            }
            assert_eq!(
                last_of(&run.hub, KEY)["attempt"]["train"]["attempt"],
                marks[0]
            );
        } else {
            let error = result.unwrap_err();
            assert!(
                format!("{error:#}").contains(match change {
                    Missing => "unreadable EVT",
                    Malformed | Conflicting => "unreadable turn",
                    _ => "news",
                }),
                "{error:#}"
            );
            nothing_landed(&run, &base).await?;
            assert!(pushes(&run).is_empty());
            assert!(last_of(&run.hub, KEY).get("train_refusals").is_none());
        }
        run.running.stop().await?;
    }
    Ok(())
}

/// Forge tells of new labels on this issue or pull request. It returns the place.
async fn labelled(run: &Run, number: u64, names: &[&str]) -> Result<u64> {
    let event = crate::risk::labelled(&format!("labelled-{number}"), "demo", number, names);
    let forge = run.fleet.hub("forge");
    Ok(forge.publish(jetstream::draft(&event)).await?.place.seq)
}

/// What a scoped mark lets pass is never about a member: its task, a hold, its
/// head, its review, its gate, its risk or the rules.
#[tokio::test]
async fn whatever_concerns_a_member_stops_a_scoped_train() -> Result<()> {
    #[derive(Clone, Copy, Debug)]
    enum News {
        Task,
        Hold,
        Head,
        Review,
        Gate,
        Risk,
        Rules,
    }
    use News::*;
    for news in [Task, Hold, Head, Review, Gate, Risk, Rules] {
        let (run, _) = on_trains(3).await?;
        run.fleet.scoped()?;
        let base = run.fleet.on(MAIN).await?;
        pass(&run, &requests(&run)).await?;
        let result = {
            let look = run.lander.exercise_train("demo");
            tokio::pin!(look);
            let gate = held_at(&run.hub, look.as_mut(), &format!("wrote:{KEY}"), saved).await;
            // Again under a new ID, as of this pull request.
            let again = |kind: &str, pr: u64| {
                let mut event = stated(&run.hub, kind)
                    .into_iter()
                    .rfind(|m| m.env.about.as_ref().and_then(|a| a.pr) == Some(pr))
                    .expect("an event of the member");
                event.env.id = format!("late-{pr}");
                event
            };
            let touch = async |who: &str, key: &str| -> Result<()> {
                let hub = run.fleet.hub(who);
                let doc = hub.doc_get(key).await?.unwrap();
                hub.doc_update(key, doc.value, doc.revision).await?;
                Ok(())
            };
            let late = match news {
                Task => {
                    labelled(&run, 13, &["tooling"]).await?;
                    None
                }
                Hold => {
                    labelled(&run, 35, &["hold"]).await?;
                    None
                }
                Head => {
                    let mut event = again("evt.forge.pr", 35);
                    event.env.about.as_mut().unwrap().head = Some("c".repeat(40));
                    Some(event)
                }
                Review => Some(again("evt.forge.review", 35)),
                Gate => Some(again("evt.tester.verdict", 36)),
                Risk => {
                    touch("forge", "doc.forge.risk.demo.35").await?;
                    None
                }
                Rules => {
                    touch("rules", "doc.rules.rules").await?;
                    None
                }
            };
            if let Some(event) = late {
                let hub = run.fleet.hub(&event.env.sender);
                hub.publish(jetstream::draft(&event)).await?;
            }
            gate.open();
            look.await
        };
        assert!(result.is_err(), "{news:?}");
        nothing_landed(&run, &base).await?;
        assert!(pushes(&run).is_empty(), "{news:?}");
        run.running.stop().await?;
    }
    Ok(())
}

/// The decision is saved, and `main` moves before its push.
#[tokio::test]
async fn a_main_that_moves_before_the_push_gets_a_new_gate() -> Result<()> {
    let (run, _) = on_trains(3).await?;
    let old = requests(&run);
    pass(&run, &old).await?;
    let main = {
        let look = run.until(|hub| gates(hub).len() == 6);
        tokio::pin!(look);
        let gate = held_at(&run.hub, look.as_mut(), &format!("wrote:{KEY}"), saved).await;
        upset(&run, Upset::Main).await?;
        let main = run.fleet.on(MAIN).await?;
        gate.open();
        look.await?;
        main
    };
    nothing_landed(&run, &main).await?;
    let next = requests(&run).split_off(3);
    assert!(next.iter().all(|job| job.body["base"] == main));
    pass(&run, &next).await?;
    run.until(|hub| landings(hub).len() == 3).await?;
    in_order(&run, &main, &[34, 35, 36]).await?;
    main_is_built(&run, &next).await?;
    run.running.stop().await?;
    Ok(())
}

/// By the steps of the README. Each time the forge's list follows the lander's late.
#[tokio::test]
async fn the_lists_switch_trains_on_and_off_in_the_middle_of_a_run() -> Result<()> {
    let (run, later) = trial(3).await?;
    forge_list(&run, false)?;
    let base = run.fleet.on(MAIN).await?;
    idle(&run).await;
    let single = requests(&run);
    assert_eq!(single.len(), 3);

    lander_list(&run, true)?;
    idle(&run).await;
    let why = "waiting for individual gates to finish";
    let statuses = told(&run.hub, 34);
    let wait = row(statuses.last().unwrap(), 5).1;
    let health = super::super::super::health(&run.fleet).await?;
    for reason in [
        why,
        "queued or running",
        single[0].body["id"].as_str().unwrap(),
    ] {
        assert!(wait.contains(reason), "{wait}");
        assert!(health.contains(reason), "{health}");
    }
    pass(&run, &single).await?;
    run.until(|hub| gates(hub).len() == 6).await?;
    nothing_landed(&run, &base).await?;
    idle(&run).await;
    let tip = saved_tip(&run).await?;
    let train = requests(&run).split_off(3);
    assert!(train.iter().all(|job| job.body["head"] == tip.merge));
    pass(&run, &train).await?;
    idle(&run).await;
    nothing_landed(&run, &base).await?;
    // Refused by the forge, whose list is still empty. The gate and the asks stay.
    let whole = (4, vec![34, 35, 36]);
    assert_eq!(pushes(&run), std::slice::from_ref(&whole));
    let hub = run.fleet.hub("lander");
    let rows = Journal::train_status(hub.as_ref(), Some("demo")).await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].to_string(),
        "demo train #34 #35 #36, refused attempts: 1"
    );
    assert_eq!(rows[0].refused_attempts, 1);
    for pr in 34..=36 {
        let status = told(&run.hub, pr).pop().unwrap();
        assert!(row(&status, 9).1.ends_with("refused attempts: 1"));
    }
    forge_list(&run, true)?;
    run.until(|hub| landings(hub).len() == 3).await?;
    assert_eq!(pushes(&run), [whole.clone(), whole]);
    idle(&run).await;
    assert!(Journal::train_status(hub.as_ref(), None).await?.is_empty());
    in_order(&run, &base, &[34, 35, 36]).await?;
    main_is_built(&run, &train).await?;
    assert_eq!(requests(&run).len(), 6);

    for ask in later {
        accepted(&run, ask).await?;
    }
    caught_up(&run).await?;
    idle(&run).await;
    let base = run.fleet.on(MAIN).await?;
    let train = requests(&run).split_off(6);
    assert_eq!(asked_for(&train), ["checks", "demo", "next"]);
    // The lander that runs reads the change by itself.
    lander_list(&run, false)?;
    idle(&run).await;
    // The train keeps its place until its work has ended, and then does not land.
    assert_eq!(last_of(&run.hub, ROSTER), json!(["demo"]));
    assert_eq!(requests(&run).len(), 9);
    pass(&run, &train).await?;
    idle(&run).await;
    assert_eq!(last_of(&run.hub, ROSTER), json!([]));
    assert_eq!(run.fleet.on(MAIN).await?, base);
    let single = requests(&run).split_off(9);
    for (job, pr) in single.iter().zip(37..) {
        let head = run.fleet.on(&format!("refs/pull/{pr}/head")).await?;
        assert_eq!(
            (&job.body["head"], &job.body["base"]),
            (&json!(head), &json!(base))
        );
    }
    assert_eq!(single.len(), 3);
    let run = run.restarted().await?;
    idle(&run).await;
    pass(&run, &single).await?;
    idle(&run).await;
    // Refused likewise.
    assert_eq!(run.fleet.on(MAIN).await?, base);
    let refused = pushes(&run).len();
    assert!(refused > 2);
    assert_eq!(requests(&run).len(), 12);
    forge_list(&run, false)?;
    // #37 lands on the pass that it has. It changes the checks, so no other pass counts now.
    run.until(|hub| landings(hub).len() > 3).await?;
    idle(&run).await;
    in_order(&run, &base, &[37]).await?;
    assert_eq!(landings(&run.hub), [34, 35, 36, 37]);
    let main = run.fleet.on(MAIN).await?;
    let fresh = requests(&run).split_off(12);
    assert_eq!(asked_for(&fresh), ["demo", "next"]);
    for (job, pr) in fresh.iter().zip(38..) {
        let head = run.fleet.on(&format!("refs/pull/{pr}/head")).await?;
        assert_eq!(
            (&job.body["head"], &job.body["base"]),
            (&json!(head), &json!(main))
        );
    }
    pass(&run, &fresh).await?;
    run.until(|hub| landings(hub).len() == 6).await?;
    assert_eq!(landings(&run.hub), [34, 35, 36, 37, 38, 39]);
    in_order(&run, &base, &[37, 38, 39]).await?;
    assert_eq!(requests(&run).len(), 14);
    let mut after = pushes(&run).split_off(2);
    assert!(after.iter().all(|(v, prs)| *v == 1 && prs.len() == 1));
    let landed = after.split_off(refused - 2);
    assert_eq!(landed, [(1, vec![37]), (1, vec![38]), (1, vec![39])]);
    assert_eq!(run.fleet.asks().await?, json!([]));
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}
