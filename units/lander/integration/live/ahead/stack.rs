//! A gate on the staged merge of the asks that are to land before it (hgl-ai#4864).
use super::super::queue_renew::{done, edit, renewal, set_aside};
use super::*;

/// Two of one unit, and one that lands before neither: it is an input of the gate of each.
const SAME: [&str; 3] = ["units/demo/src/a", "units/demo/src/b", DEMO_PLAN];
const OTHER: &str = "units/next/src/a";

/// The staged merges that the forge keeps.
pub(super) async fn kept(run: &Run) -> Result<Vec<String>> {
    let args = ["for-each-ref", "--format=%(refname)", "refs/landing/ahead/"];
    let refs = run.fleet.rig.primary.run_checked(&args, None, None).await?;
    let id = |name: &str| name.rsplit('/').next().unwrap().to_owned();
    Ok(refs.lines().map(id).collect())
}

/// An ask for each of these files, whose gates of `demo` end by [end] alone.
async fn begun(files: &[&str], (gates, most): (u32, u32), late: &str) -> Result<Run> {
    let rig = rig_with(&CHECKS, &[(files[0], "2\n")]).await?;
    let set = set_up(rig, Work::Slow("demo"), gates).await?;
    figures(&set.0, gates, most)?;
    asked_of(set, files, late).await
}

fn figures(fleet: &Fleet, gates: u32, most: u32) -> Result<()> {
    let lease = 3 * RETRY;
    fleet.figures(&format!(
        "retry_seconds={RETRY}\nlease_seconds={lease}\ngates_ahead={gates}\nstack_ahead={most}"
    ))
}

/// The build of the newest gate of this pull request counts no more.
async fn replace(run: &Run, pr: u64) -> Result<()> {
    let builder = run.fleet.hub("builder");
    let all = stated(&run.hub, GATE);
    let m = all.iter().rfind(|m| m.body["issue"] == pr).unwrap();
    let key = format!("doc.builder.build.{}", m.body["id"].as_str().unwrap());
    let mut doc = builder.doc_get(&key).await?.unwrap();
    doc.value["replaced"] = json!({"by":"20261220-070100-ab0009"});
    builder.doc_update(&key, doc.value, doc.revision).await?;
    Ok(())
}

pub(super) async fn leaves(run: &Run, pr: u64) -> Result<()> {
    // Train admission advances the entry's revision.
    let queue = run.fleet.hub("lander").doc_get(QUEUE).await?.unwrap();
    let asks = hgl_ai_lander::queue::read_document("demo", &queue.value)?;
    let ask = asks.iter().find(|ask| ask.pr == pr).unwrap();
    let item = json!({
        "repo":ask.repo,"pr":pr,"head":ask.head,"at":ask.revision,"id":ask.request
    });
    let body = json!({"way":"drop","item":item,"reason":"gone"});
    let drop = Draft::new("req.lander.override", body).id(format!("drop-{pr}"));
    let reply = run.fleet.ask("operator", drop).await?;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    Ok(())
}

/// A status of this pull request says this on line 5.
fn says(hub: &MemoryHub, pr: u64, what: &str) -> bool {
    told(hub, pr).iter().any(|m| row(m, 5).1.contains(what))
}

/// The base is this commit with the head of that pull request merged into it.
async fn is_on(run: &Run, base: &str, first: &str, pr: u64) -> Result<()> {
    let head = run.fleet.on(&format!("refs/pull/{pr}/head")).await?;
    let parents = run.fleet.rig.primary.parents_of(base).await?;
    assert_eq!(parents, [first.to_owned(), head]);
    Ok(())
}

fn first(run: &Run) -> String {
    run.fleet.rig.staged.main.clone()
}

fn asked_for(hub: &MemoryHub) -> Vec<u64> {
    gates(hub).into_iter().map(|(pr, _)| pr).collect()
}

/// The first two are of one unit. A restart leaves the lander an empty workspace.
#[tokio::test]
async fn a_pass_on_top_of_another_lands_without_a_new_gate() -> Result<()> {
    for restart in [false, true] {
        let mut run = begun(&SAME, (6, 3), "").await?;
        run.until(|hub| gates(hub).len() == 3).await?;
        let main = first(&run);
        let on = gates(&run.hub);
        let base = on[1].1.clone();
        assert_eq!(
            on,
            [(34, main.clone()), (35, base.clone()), (36, main.clone())]
        );
        is_on(&run, &base, &main, 34).await?;
        // Both are there when the request leaves.
        assert_eq!(kept(&run).await?, [base.as_str()]);
        let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
        let rows = saved["gates"].as_array().unwrap();
        let row = rows.iter().find(|row| row["request"] == "land-35").unwrap();
        assert_eq!(
            (&row["main"], &row["on"]),
            (&json!(base), &json!(["land-34"]))
        );

        let primary = &run.fleet.rig.primary;
        let head = run.fleet.on("refs/pull/35/head").await?;
        let tree = primary.merge_tree(&base, &head).await?.unwrap();
        end(&run, 35, Work::Pass).await?;
        if restart {
            run = run.restarted().await?;
        }
        // No answer ever comes for #34.
        run.until_or_refused(|hub| landings(hub).len() == 3).await?;
        assert_eq!(landings(&run.hub), [34, 35, 36]);
        assert_eq!(gates(&run.hub), on, "restart: {restart}");
        let events = stated(&run.hub, LANDED);
        let a = &events[0].body["merge"];
        let b = &events[1].body["merge"];
        assert_eq!(a["previous_main"], main);
        assert_eq!(a["merge_commit"], b["previous_main"]);
        assert_eq!(a["resulting_main"], b["merge_commit"]);
        let tip = b["merge_commit"].as_str().unwrap();
        assert_eq!(run.fleet.rig.primary.tree_of(tip).await?, tree);
        // No gate names it since the second landed.
        assert_eq!(kept(&run).await?, [""; 0]);
        run.running.stop().await?;
    }
    Ok(())
}

/// The label `later` only delays a start here, and this pull request has it.
async fn starts_later(run: &Run, pr: u64) -> Result<()> {
    let file = run.fleet.dir.path().join("host.toml");
    let text = std::fs::read_to_string(&file)?;
    let list = "[lander]\nwait_labels=['later']\n";
    std::fs::write(file, text.replacen("[lander]\n", list, 1))?;
    let facts = run.fleet.facts().await?;
    let wait = crate::risk::pull_labelled(&facts, "label-on", &["tier-2", "later"]);
    let head = run.fleet.on(&format!("refs/pull/{pr}/head")).await?;
    let wait = for_other(&[wait], &run.fleet.rig.staged.head, &head, pr - 34);
    run.fleet.publish(&wait).await
}

/// #8492: without a train. No gate starts under the label, and one that has begun lands.
#[tokio::test]
async fn a_label_that_only_delays_a_start_holds_back_no_gate_that_has_begun() -> Result<()> {
    for begins in [false, true] {
        let run = begun(&SAME[..1], (6, 0), "").await?;
        if begins {
            run.until(|hub| gates(hub).len() == 1).await?;
        }
        starts_later(&run, 34).await?;
        if !begins {
            let held = ("fails", "no new gate under the label later");
            run.until(|hub| told(hub, 34).pop().is_some_and(|m| row(&m, 7) == held))
                .await?;
            assert!(gates(&run.hub).is_empty());
        } else {
            end(&run, 34, Work::Pass).await?;
            run.until(|hub| landings(hub) == [34]).await?;
            assert_eq!(gates(&run.hub).len(), 1);
        }
        run.running.stop().await?;
    }
    Ok(())
}

/// The gate of the second covers both, whichever of them has the label.
#[tokio::test]
async fn a_passed_stack_lands_under_a_label_that_only_delays_a_start() -> Result<()> {
    for pr in [34, 35] {
        let run = begun(&SAME[..2], (6, 3), "").await?;
        run.until(|hub| gates(hub).len() == 2).await?;
        end(&run, 35, Work::Pass).await?;
        starts_later(&run, pr).await?;
        run.until_or_refused(|hub| landings(hub).len() == 2 || gates(hub).len() > 2)
            .await?;
        assert_eq!(landings(&run.hub), [34, 35], "{pr}");
        assert_eq!(gates(&run.hub).len(), 2);
        run.running.stop().await?;
    }
    Ok(())
}

/// The gate of the second has passed on one platform, and the build on the other counts no more.
#[tokio::test]
async fn a_stacked_gate_with_one_pass_goes_on_under_a_label_that_only_delays_a_start() -> Result<()>
{
    let rig = rig_with(&CHECKS, &[(SAME[0], "2\n")]).await?;
    let set = set_up(rig, Work::Slow("demo"), 6).await?;
    figures(&set.0, 6, 3)?;
    let rows = units().replacen(
        "units.demo]\nverdicts=['linux-x86_64']",
        "units.demo]\nverdicts=['linux-x86_64','macos-arm64']",
        1,
    );
    Fleet::rows(set.0.dir.path(), &rows)?;
    let run = asked_of(set, &SAME[..2], "").await?;
    run.until(|hub| gates(hub).len() == 4).await?;
    let (builder, tester) = (run.fleet.hub("builder"), run.fleet.hub("tester"));
    let all = stated(&run.hub, GATE);
    for m in all.iter().filter(|m| m.body["issue"] == 35) {
        let [id, base, head] = ["id", "base", "head"].map(|k| m.body[k].as_str().unwrap());
        let tree = run.fleet.rig.primary.merge_tree(base, head).await?;
        let (tree, work) = (tree.unwrap(), Work::Pass);
        answer_gate(builder.as_ref(), tester.as_ref(), work, m, id, &tree).await?;
    }
    replace(&run, 35).await?;
    starts_later(&run, 35).await?;
    run.until_or_refused(|hub| gates(hub).len() == 5).await?;
    assert_eq!(asked_for(&run.hub)[4], 35);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_hold_below_the_passing_tip_prevents_the_whole_landing() -> Result<()> {
    let run = begun(&SAME[..2], (6, 3), "").await?;
    run.until(|hub| gates(hub).len() == 2).await?;
    let facts = run.fleet.facts().await?;
    let hold = crate::risk::pull_labelled(&facts, "label-on", &["tier-2", "hold"]);
    run.fleet.publish(&[hold]).await?;
    end(&run, 35, Work::Pass).await?;
    // The ordinary path asks for #35 alone once #34 is no longer eligible.
    run.until_or_refused(|hub| gates(hub).len() == 3).await?;
    assert_eq!(gates(&run.hub)[2], (35, first(&run)));
    assert!(told(&run.hub, 34).iter().any(|m| row(m, 7).0 == "fails"));
    assert!(landings(&run.hub).is_empty());
    assert_eq!(run.fleet.on(MAIN).await?, first(&run));
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn the_third_gate_alone_lands_three_in_order() -> Result<()> {
    let files = [SAME[0], SAME[1], "units/demo/src/c"];
    let run = begun(&files, (6, 3), "").await?;
    run.until(|hub| gates(hub).len() == 3).await?;
    end(&run, 36, Work::Pass).await?;
    run.until_or_refused(|hub| landings(hub).len() == 3).await?;
    assert_eq!(landings(&run.hub), [34, 35, 36]);
    let tip = run.fleet.on(MAIN).await?;
    for event in stated(&run.hub, LANDED) {
        assert_eq!(event.body["merge"]["resulting_main"], tip);
    }
    assert_eq!(asked_for(&run.hub), [34, 35, 36]);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn only_the_gates_on_top_of_one_that_leaves_are_asked_for_again() -> Result<()> {
    let run = begun(&SAME, (6, 3), "").await?;
    run.until(|hub| gates(hub).len() == 3).await?;
    leaves(&run, 34).await?;
    run.until(|hub| gates(hub).len() == 4).await?;
    let main = first(&run);
    assert_eq!(gates(&run.hub)[3], (35, main.clone()));
    end(&run, 35, Work::Pass).await?;
    run.until_or_refused(|hub| landings(hub).len() == 2).await?;
    assert_eq!(landings(&run.hub), [35, 36]);
    assert_eq!(asked_for(&run.hub), [34, 35, 36, 35]);
    assert_eq!(kept(&run).await?, [""; 0]);
    run.running.stop().await?;
    Ok(())
}

/// It can be the fault of the one below.
#[tokio::test]
async fn a_failure_on_top_of_another_counts_once_that_has_landed() -> Result<()> {
    for lands in [true, false] {
        let run = begun(&SAME, (6, 3), "").await?;
        run.until(|hub| gates(hub).len() == 3).await?;
        end(&run, 35, Work::BuildFails).await?;
        run.until_or_refused(|hub| says(hub, 35, "That was on top of #34"))
            .await?;
        assert!(stated(&run.hub, REFUSED).is_empty());
        if lands {
            end(&run, 34, Work::Pass).await?;
            run.until(|hub| !stated(hub, REFUSED).is_empty()).await?;
            assert_eq!(landings(&run.hub)[0], 34);
            let refused = stated(&run.hub, REFUSED).remove(0);
            assert_eq!(refused.env.about.unwrap().pr, Some(35));
            assert_eq!(refused.body["failure"], "build_failed");
            assert_eq!(asked_for(&run.hub), [34, 35, 36]);
        } else {
            leaves(&run, 34).await?;
            run.until_or_refused(|hub| gates(hub).len() == 4).await?;
            assert_eq!(gates(&run.hub)[3], (35, first(&run)));
            assert!(stated(&run.hub, REFUSED).is_empty());
        }
        run.running.stop().await?;
    }
    Ok(())
}

/// The second needs neither of the others, whose gates are both under way.
#[tokio::test]
async fn an_independent_unit_passes_a_stack_and_asks_for_no_new_gate() -> Result<()> {
    let run = begun(&[SAME[0], OTHER, SAME[1]], (6, 3), "").await?;
    run.until(|hub| gates(hub).len() == 3).await?;
    is_on(&run, &gates(&run.hub)[2].1, &first(&run), 34).await?;
    run.until_or_refused(|hub| !landings(hub).is_empty())
        .await?;
    assert_eq!(landings(&run.hub), [35]);
    // Main moved before the tip passed. Even an input-equivalent pass
    // cannot land the stack. Finish a full look before answering #34.
    end(&run, 36, Work::Pass).await?;
    run.until_or_refused(|hub| says(hub, 36, "passed on top of #34"))
        .await?;
    tokio::select! {
        () = run.idle.notified() => {}
        ended = run.lander.work() => panic!("{ended:?}"),
    }
    assert_eq!(landings(&run.hub), [35]);
    end(&run, 34, Work::Pass).await?;
    run.until_or_refused(|hub| landings(hub).len() == 3).await?;
    assert_eq!(landings(&run.hub), [35, 34, 36]);
    assert_eq!(asked_for(&run.hub), [34, 35, 36]);
    run.running.stop().await?;
    Ok(())
}

/// The first in the queue lacks a fact until the second has its gate.
#[tokio::test]
async fn a_late_ask_goes_on_top_and_voids_nothing() -> Result<()> {
    let late = "evt.forge.review";
    let run = begun(&SAME, (6, 3), late).await?;
    run.until(|hub| gates(hub).len() == 2).await?;
    let main = first(&run);
    assert_eq!(gates(&run.hub), [(35, main.clone()), (36, main.clone())]);
    let mut facts = run.fleet.facts().await?;
    facts.retain(|m| m.env.kind == late);
    run.fleet.publish(&facts).await?;
    run.until(|hub| gates(hub).len() == 3).await?;
    let (pr, base) = gates(&run.hub).remove(2);
    assert_eq!(pr, 34);
    is_on(&run, &base, &main, 35).await?;
    // Its own pass is in first, and it lands second all the same.
    end(&run, 34, Work::Pass).await?;
    // The passed tip also covers the earlier gate of #35.
    run.until_or_refused(|hub| landings(hub).len() == 3).await?;
    assert_eq!(landings(&run.hub), [35, 34, 36]);
    assert_eq!(asked_for(&run.hub), [35, 36, 34]);
    run.running.stop().await?;
    Ok(())
}

/// Both write one file. The second takes none of the two places.
#[tokio::test]
async fn a_conflict_with_the_one_below_waits_for_that() -> Result<()> {
    let run = begun(&[SAME[0], SAME[0], SAME[2]], (2, 3), "").await?;
    run.until_or_refused(|hub| gates(hub).len() == 2 && says(hub, 35, "conflicts with #34"))
        .await?;
    assert_eq!(asked_for(&run.hub), [34, 36]);
    leaves(&run, 34).await?;
    run.until_or_refused(|hub| gates(hub).len() == 3).await?;
    assert_eq!(gates(&run.hub)[2], (35, first(&run)));
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

/// The builder judges by the `checks` that have landed.
#[tokio::test]
async fn nothing_is_stacked_on_a_change_of_the_checks() -> Result<()> {
    let run = begun(&["units/checks/src/a", SAME[0], SAME[1]], (6, 3), "").await?;
    run.until(|hub| gates(hub).len() == 3).await?;
    let main = first(&run);
    assert_eq!(gates(&run.hub), [34, 35, 36].map(|pr| (pr, main.clone())));
    assert_eq!(kept(&run).await?, [""; 0]);
    run.running.stop().await?;
    Ok(())
}

/// The gate of the checks reads the whole tree, so it is on the one that they land on.
#[tokio::test]
async fn a_change_of_the_checks_stands_on_another_unit_ahead_of_it() -> Result<()> {
    let run = begun(&[SAME[0], "units/checks/src/a"], (6, 3), "").await?;
    run.until_or_refused(|hub| says(hub, 35, "passed on top of #34"))
        .await?;
    let on = gates(&run.hub);
    let main = first(&run);
    assert_eq!(asked_for(&run.hub), [34, 35]);
    assert_eq!(on[0].1, main);
    is_on(&run, &on[1].1, &main, 34).await?;
    assert!(landings(&run.hub).is_empty());
    end(&run, 34, Work::Pass).await?;
    run.until_or_refused(|hub| landings(hub).len() == 2).await?;
    // The tree is the same once the first has landed, so no gate is asked for again.
    assert_eq!(landings(&run.hub), [34, 35]);
    assert_eq!(gates(&run.hub), on);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn an_ask_past_the_figure_leaves_its_place_to_the_next() -> Result<()> {
    let files = [SAME[0], SAME[1], "units/demo/src/c", SAME[2]];
    let run = begun(&files, (3, 1), "").await?;
    let deep = "stand on 2 changes (#34, #35), and figures.stack_ahead is 1";
    run.until(|hub| gates(hub).len() == 3 && says(hub, 36, deep))
        .await?;
    assert_eq!(asked_for(&run.hub), [34, 35, 37]);
    // Once the first has landed it would stand on one.
    end(&run, 34, Work::Pass).await?;
    run.until_or_refused(|hub| gates(hub).len() == 4).await?;
    assert_eq!(asked_for(&run.hub), [34, 35, 37, 36]);
    let main = run.fleet.on(MAIN).await?;
    is_on(&run, &gates(&run.hub)[3].1, &main, 35).await?;
    run.running.stop().await?;
    Ok(())
}

/// The first in the queue comes late, and one of the two under the last has landed.
#[tokio::test]
async fn a_late_ask_goes_on_top_of_a_stack_that_has_landed_in_part() -> Result<()> {
    let late = "evt.forge.review";
    let files = [SAME[0], SAME[1], "units/demo/src/c", "units/demo/src/d"];
    let run = begun(&files, (6, 3), late).await?;
    run.until(|hub| gates(hub).len() == 3).await?;
    assert_eq!(asked_for(&run.hub), [35, 36, 37]);
    end(&run, 35, Work::Pass).await?;
    run.until_or_refused(|hub| landings(hub).len() == 1).await?;
    let mut facts = run.fleet.facts().await?;
    facts.retain(|m| m.env.kind == late);
    run.fleet.publish(&facts).await?;
    run.until_or_refused(|hub| gates(hub).len() == 4).await?;
    for pr in [36, 37, 34] {
        end(&run, pr, Work::Pass).await?;
    }
    run.until_or_refused(|hub| landings(hub).len() == 4).await?;
    assert_eq!(landings(&run.hub), [35, 36, 37, 34]);
    assert_eq!(asked_for(&run.hub), [35, 36, 37, 34]);
    run.running.stop().await?;
    Ok(())
}

/// Both gates are on `main`, from before the figure was raised.
#[tokio::test]
async fn a_pass_that_the_one_ahead_will_void_is_replaced_before_that_lands() -> Result<()> {
    let run = begun(&SAME, (6, 0), "").await?;
    run.until(|hub| gates(hub).len() == 3).await?;
    end(&run, 35, Work::Pass).await?;
    figures(&run.fleet, 6, 3)?;
    run.until_or_refused(|hub| gates(hub).len() == 4).await?;
    let (pr, base) = gates(&run.hub).remove(3);
    assert_eq!(pr, 35);
    is_on(&run, &base, &first(&run), 34).await?;
    end(&run, 35, Work::Pass).await?;
    end(&run, 34, Work::Pass).await?;
    run.until_or_refused(|hub| landings(hub).len() == 3).await?;
    assert_eq!(landings(&run.hub), [34, 35, 36]);
    assert_eq!(asked_for(&run.hub), [34, 35, 36, 35]);
    run.running.stop().await?;
    Ok(())
}

/// The gate of the second was on `main`, from before the figure was raised. The first is an
/// input of it, and can mend what failed.
#[tokio::test]
async fn a_failure_on_main_ends_no_ask_that_one_ahead_holds_up() -> Result<()> {
    for work in [Work::BuildFails, Work::NotRun] {
        let run = begun(&SAME, (6, 0), "").await?;
        run.until(|hub| gates(hub).len() == 3).await?;
        figures(&run.fleet, 6, 3)?;
        end(&run, 35, work).await?;
        run.until_or_refused(|hub| gates(hub).len() == 4).await?;
        assert!(stated(&run.hub, REFUSED).is_empty());
        let (pr, base) = gates(&run.hub).remove(3);
        assert_eq!(pr, 35);
        is_on(&run, &base, &first(&run), 34).await?;
        end(&run, 35, Work::Pass).await?;
        end(&run, 34, Work::Pass).await?;
        run.until_or_refused(|hub| landings(hub).len() == 3).await?;
        assert_eq!(landings(&run.hub), [34, 35, 36]);
        assert_eq!(asked_for(&run.hub), [34, 35, 36, 35]);
        run.running.stop().await?;
    }
    Ok(())
}

/// Its build was replaced, so its gate is to be asked for again.
#[tokio::test]
async fn nothing_new_is_asked_for_past_a_figure_that_fell() -> Result<()> {
    let files = [SAME[0], SAME[1], "units/demo/src/c"];
    let run = begun(&files, (6, 3), "").await?;
    run.until(|hub| gates(hub).len() == 3).await?;
    end(&run, 36, Work::Pass).await?;
    run.until_or_refused(|hub| says(hub, 36, "passed on top of #34, #35"))
        .await?;
    figures(&run.fleet, 6, 1)?;
    replace(&run, 36).await?;
    let deep = "stand on 2 changes (#34, #35), and figures.stack_ahead is 1";
    run.until_or_refused(|hub| says(hub, 36, deep)).await?;
    assert_eq!(asked_for(&run.hub), [34, 35, 36]);
    figures(&run.fleet, 6, 3)?;
    run.until_or_refused(|hub| gates(hub).len() == 4).await?;
    assert_eq!(asked_for(&run.hub), [34, 35, 36, 36]);
    run.running.stop().await?;
    Ok(())
}

/// The moves of the staged bases and their fence that reached the forge, one row a push.
/// Each move is its old commit, its new one and the ref.
fn moved(run: &Run) -> Vec<Vec<[String; 3]>> {
    let file = run.fleet.rig.primary.path().join("hooks/ahead");
    let text = std::fs::read_to_string(file).unwrap_or_default();
    let row = |line: &str| {
        let words: Vec<_> = line.split(' ').skip(1).map(String::from).collect();
        words.as_chunks::<3>().0.to_vec()
    };
    text.lines().map(row).collect()
}

/// An unrelated landing makes the planned base another one than the saved one, which counts
/// and is asked for again. The forge lost it, and does not take it at first.
#[tokio::test]
async fn no_request_leaves_before_the_forge_has_its_saved_base_again() -> Result<()> {
    let run = begun(&[OTHER, SAME[0], SAME[1]], (6, 3), "").await?;
    run.until(|hub| gates(hub).len() == 3).await?;
    let (pr, base) = gates(&run.hub).remove(2);
    assert_eq!(pr, 36);
    end(&run, 36, Work::Pass).await?;
    replace(&run, 36).await?;
    let primary = &run.fleet.rig.primary;
    let name = format!("refs/landing/ahead/{base}");
    let args = ["update-ref", "-d", &name];
    primary.run_checked(&args, None, None).await?;
    std::fs::write(primary.path().join("hooks/no-ahead"), "once\ntwice\n")?;
    // In one run: a restart has neither the commit nor the ref, and plans a new base.
    run.until(|hub| gates(hub).len() == 4).await?;
    assert_eq!(landings(&run.hub), [34]);
    assert_eq!(gates(&run.hub)[3], (36, base.clone()));
    // The one from before the loss, two that were refused, and the one before the request.
    let all = moved(&run).into_iter().flatten();
    assert_eq!(all.filter(|[_, new, _]| *new == base).count(), 4);
    assert_eq!(primary.resolve_commit(&name).await?, base);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

/// A later holder of the lease moves the fence right after this one did.
#[tokio::test]
async fn a_holder_whose_fence_has_moved_deletes_no_base() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let run = begun(&SAME, (6, 3), "").await?;
    run.until(|hub| gates(hub).len() == 3).await?;
    let primary = &run.fleet.rig.primary;
    let hooks = primary.path().join("hooks");
    std::fs::remove_file(hooks.join("ahead"))?;
    let (fence, other) = ("refs/landing/ahead-fence", first(&run));
    let hook = hooks.join("post-receive");
    let text = format!(
        "#!/bin/sh\ngrep -q ' {fence}$' || exit 0\n[ ! -e hooks/taken ] || exit 0\n\
         : >hooks/taken\ngit update-ref {fence} {other}\n"
    );
    std::fs::write(&hook, text)?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
    let name = format!("refs/landing/ahead/{}", gates(&run.hub)[1].1);
    let file = primary.path().join(&name);
    assert!(file.exists());
    leaves(&run, 34).await?;
    run.until(|_| !file.exists()).await?;
    // The push with the old fence did not reach the forge. The fence moved anew from where
    // the other holder had left it, and only then went the base, with the fence.
    let all = moved(&run);
    assert_eq!(all.len(), 3, "{all:?}");
    let [[_, _, at]] = all[0].as_slice() else {
        panic!("{all:?}")
    };
    assert_eq!(at, fence);
    let [[old, next, at]] = all[1].as_slice() else {
        panic!("{all:?}")
    };
    assert_eq!((old, at.as_str()), (&other, fence));
    assert_eq!(all[2].len(), 2);
    assert!(all[2].iter().any(|[old, _, at]| old == next && at == fence));
    assert!(all[2].iter().any(|[_, _, at]| *at == name));
    run.running.stop().await?;
    Ok(())
}

/// No gate names the base that the forge does not let go.
#[tokio::test]
async fn a_base_that_cannot_be_deleted_holds_up_no_gate() -> Result<()> {
    let run = begun(&SAME, (6, 3), "").await?;
    let (main, primary) = (first(&run), &run.fleet.rig.primary);
    let name = format!("refs/landing/ahead/{main}");
    let args = ["update-ref", &name, &main];
    primary.run_checked(&args, None, None).await?;
    let refusing = primary.path().join("hooks/no-drop");
    std::fs::write(&refusing, "")?;
    run.until(|hub| gates(hub).len() == 3).await?;
    let (pr, base) = gates(&run.hub).remove(1);
    assert_eq!(pr, 35);
    is_on(&run, &base, &main, 34).await?;
    let tried = |row: &Vec<[String; 3]>| row.iter().any(|[_, _, at]| *at == name);
    assert!(moved(&run).iter().any(tried));
    let file = primary.path().join(&name);
    assert!(file.exists());
    std::fs::remove_file(refusing)?;
    run.until(|_| !file.exists()).await?;
    assert_eq!(kept(&run).await?, [base.as_str()]);
    run.running.stop().await?;
    Ok(())
}

/// The drop saves under one lease and takes another. A holder between the two could have
/// deleted a base that no gate names yet.
#[tokio::test]
async fn a_drop_during_a_look_has_the_fence_moved_before_a_base_is_used() -> Result<()> {
    const FENCE: &str = "refs/landing/ahead-fence";
    let run = begun(&[OTHER, SAME[0], SAME[1]], (6, 3), "").await?;
    // The look has moved the fence and judged the first two.
    let held = run.hub.gate("get:doc.forge.risk.demo.36");
    let dropped = std::cell::Cell::new(false);
    let drop = async {
        held.reached().await;
        leaves(&run, 34).await?;
        dropped.set(true);
        held.open();
        std::future::pending::<Result<()>>().await
    };
    tokio::select! {
        biased;
        ended = drop => ended?,
        ended = run.until(|hub| asked_for(hub).contains(&36)) => ended?,
    }
    assert!(dropped.get());
    assert_eq!(asked_for(&run.hub), [35, 36]);
    let base = gates(&run.hub).remove(1).1;
    is_on(&run, &base, &first(&run), 35).await?;
    let all = moved(&run);
    let alone = |row: &&Vec<[String; 3]>| matches!(row.as_slice(), [[_, _, at]] if at == FENCE);
    assert_eq!(all.iter().filter(alone).count(), 2, "{all:?}");
    // The request left on a base that was pushed after that.
    let last = all.last().unwrap();
    assert_eq!(last.len(), 1, "{all:?}");
    assert_eq!(last[0][1], base);
    assert_eq!(kept(&run).await?, [base.as_str()]);
    run.running.stop().await?;
    Ok(())
}

/// The saved gate of the second names a part of its commit. A renewal of the document drops
/// that row. Without one the document reads, and the row counts for nothing.
#[tokio::test]
async fn a_saved_base_that_is_no_commit_holds_up_no_ask() -> Result<()> {
    for renewed in [true, false] {
        let run = begun(&SAME, (6, 3), "").await?;
        run.until(|hub| gates(hub).len() == 3).await?;
        let (at, _) = edit(&run.fleet, |value| {
            let mut rows = value["gates"].as_array_mut().unwrap().iter_mut();
            let row = rows.find(|row| row["request"] == "land-35").unwrap();
            assert_eq!(row["on"], json!(["land-34"]));
            row["main"] = json!(row["main"].as_str().unwrap()[..12]);
            if renewed {
                value["fences"] = json!(7);
            }
        })
        .await?;
        let run = run.restarted().await?;
        if renewed {
            done(renewal(&run.fleet, at).await?);
            let said = set_aside(&run.hub);
            assert!(said.contains("gates row"), "{said}");
        }
        end(&run, 34, Work::Pass).await?;
        run.until_or_refused(|hub| gates(hub).len() == 4).await?;
        assert_eq!(landings(&run.hub), [34]);
        assert_eq!(gates(&run.hub)[3], (35, run.fleet.on(MAIN).await?));
        end(&run, 35, Work::Pass).await?;
        run.until_or_refused(|hub| landings(hub).len() == 3).await?;
        assert_eq!(landings(&run.hub), [34, 35, 36]);
        assert_eq!(asked_for(&run.hub), [34, 35, 36, 35]);
        run.running.stop().await?;
    }
    Ok(())
}

/// Recovery must use the individual merges even when the batch has the same tree.
#[tokio::test]
async fn a_confirmed_stack_retries_only_its_original_mirror_refs() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let run = begun(&SAME[..2], (6, 3), "").await?;
    // The background risk loop also waits for RETRY. Drive the service by
    // gate and landing events so its timer cannot advance the lease clock.
    tokio::select! {
        () = run.hub.until(|hub| gates(hub).len() == 2) => {}
        ended = run.lander.work() => panic!("{ended:?}"),
    }
    let mirror = &run.fleet.rig._mirror;
    let prefix = "refs/landing/34";
    let tip = "refs/landing/35";
    let first_merge = mirror.resolve_commit(prefix).await?;
    let last_merge = mirror.resolve_commit(tip).await?;
    let up = mirror.path().to_owned();
    let down = up.with_extension("down");
    let hook = run.fleet.rig.primary.path().join("hooks/post-receive");
    let (from, to) = (up.display(), down.display());
    let script = format!("#!/bin/sh\nif grep -q {MAIN}; then mv '{from}' '{to}'; fi\n");
    std::fs::write(&hook, script)?;
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
    end(&run, 35, Work::Pass).await?;
    tokio::select! {
        () = run.hub.until(|hub| landings(hub).len() == 2 || !stated(hub, REFUSED).is_empty()) => {}
        ended = run.lander.work() => panic!("{ended:?}"),
    }
    assert_eq!(landings(&run.hub), [34, 35]);
    let events = stated(&run.hub, LANDED);
    assert_ne!(events[0].body["merge"]["merge_commit"], first_merge);
    assert_ne!(events[1].body["merge"]["merge_commit"], last_merge);

    // Finish settlement with the mirror still down.
    let run = run.restarted().await?;
    let error = run.lander.exercise_round("demo").await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("the second host lacks the last landing"),
        "{error:#}"
    );
    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    let owed = saved["unstage"].as_array().unwrap();
    assert_eq!(owed.len(), 2);
    assert!(owed.contains(&json!([34, first_merge])));
    assert!(owed.contains(&json!([35, last_merge])));
    std::fs::rename(&down, &up)?;
    let newer = first(&run);
    run.fleet
        .rig
        ._mirror
        .run_checked(&["update-ref", tip, &newer, &last_merge], None, None)
        .await?;

    // Each settlement drains one pair, including a superseded one.
    run.lander.exercise_round("demo").await?;
    run.lander.exercise_round("demo").await?;
    let remote = &run.fleet.rig.remote;
    assert_eq!(remote.ws.remote_ref(&remote.mirror, prefix).await?, None);
    assert_eq!(
        remote.ws.remote_ref(&remote.mirror, tip).await?,
        Some(newer)
    );
    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    assert!(saved.get("unstage").is_none());
    run.running.stop().await?;
    Ok(())
}
