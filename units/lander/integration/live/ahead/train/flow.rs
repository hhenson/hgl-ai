//! Recover the accepted mark through queue-renew, including a publication cut.
use super::super::super::queue_renew::{done, edit, renewal};
use super::*;

/// Replace the played repository gate with a decision that omitted all needs.
/// The merge objects and queue acceptances are those of the real preview.
async fn ungated(run: &Run, members: &[Staged]) -> Result<()> {
    let names = [
        "pull-request",
        "reviewed",
        "signed",
        "no-finding",
        "merges",
        "no-hold",
        "tested",
    ];
    let omitted: Vec<_> = names.iter().map(|name| json!({"name":name})).collect();
    let exceptions: Vec<_> = names
        .iter()
        .map(|name| json!({"kind":"omitted","proof":name}))
        .collect();
    let review = json!({"revision":31,"outcome":"skipped","judged":{
        "rule":{"id":"restore","rev":0,"needs":[]},"exceptions":exceptions}});
    let (_, raw) = edit(&run.fleet, |raw| {
        let fields = raw.as_object_mut().unwrap();
        for key in ["train_gate", "train_jobs", "train_sent", "train_answers"] {
            fields.remove(key);
        }
        let record = &mut raw["attempt"];
        record.as_object_mut().unwrap().remove("proofs");
        record["unit"]["platforms"] = json!([]);
        record["review"] = review.clone();
        for earlier in record["train"]["prefix"].as_array_mut().unwrap() {
            earlier["review"] = review.clone();
        }
        let mark = &mut record["train"]["attempt"];
        mark["v"] = json!(5);
        let land = &mut mark["land"];
        land["repo"] = json!("demo");
        land["rules_rev"] = json!(31);
        for member in land["members"].as_array_mut().unwrap() {
            member["issue"] = json!(member["pr"].as_u64().unwrap() - 22);
            member["judged"] = json!({"row":{"id":"restore","rev":0},"needs":[],"omitted":omitted});
        }
        let bounds = land["evidence"]["hub"].as_array_mut().unwrap();
        let created = bounds[0]["created"].clone();
        bounds.retain(|b| b["stream"] == "EVT" || b["stream"] == "KV_doc_rules");
        for m in members {
            bounds.push(json!({"stream":"KV_doc_forge","created":created,"after":95,
                "subject":format!("$KV.doc_forge.risk.demo.{}",m.pr)}));
        }
    })
    .await?;
    accept_train(run, members, &raw["attempt"]["train"]["attempt"]).await
}

#[tokio::test]
async fn gate_free_restart_checks_the_prefix_and_tip_before_any_event() -> Result<()> {
    for missing in [0, 2] {
        let run = asked(Work::Silent, super::super::THREE, 6).await?;
        caught_up(&run).await?;
        let (run, members) = dispatch_three(run, false).await?;
        ungated(&run, &members).await?;
        edit(&run.fleet, |raw| {
            let record = &mut raw["attempt"];
            for (i, name) in ["demo", "next", "builder"].into_iter().enumerate() {
                if i == missing {
                    continue;
                }
                let unit = json!({"unit":name,"platforms":["linux-x86_64"]});
                if i == 2 {
                    record["unit"] = unit;
                } else {
                    record["train"]["prefix"][i]["unit"] = unit;
                }
            }
        })
        .await?;
        let mut journal = Journal::acquire(run.fleet.hub("lander"), "demo", "restart", TTL).await?;
        let err = journal
            .finish(&run.fleet.rig.restart().await?)
            .await
            .unwrap_err();
        let why = format!("wrong saved deployment for #{}", members[missing].pr);
        assert!(err.to_string().contains(&why), "{err:#}");
        assert!(landings(&run.hub).is_empty());
        run.running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_directory_without_a_manifest_has_no_deployment_on_restart_or_renewal() -> Result<()> {
    let paths = ["units/examples/README.md", "src/b", "units/docs/guide.md"];
    for renew in [false, true] {
        let (run, _) = repository(&paths, 3).await?;
        let (run, members) = dispatch_three(run, false).await?;
        ungated(&run, &members).await?;
        let run = if renew {
            // Leave only the accepted mark to reconstruct the events.
            let (at, _) = edit(&run.fleet, |raw| raw["attempt"] = Value::Null).await?;
            let run = run.restarted().await?;
            done(renewal(&run.fleet, at).await?);
            run
        } else {
            let mut journal =
                Journal::acquire(run.fleet.hub("lander"), "demo", "restart", TTL).await?;
            journal.finish(&run.fleet.rig.restart().await?).await?;
            run
        };
        assert_eq!(landings(&run.hub), [34, 35, 36]);
        suffixes(&run, !renew);
        for event in stated(&run.hub, LANDED) {
            assert_eq!(event.body["units"], json!([]));
        }
        run.running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_lost_acceptance_does_not_block_gate_free_renewal() -> Result<()> {
    for cut in [0, 1] {
        let (run, members) = dispatched(false).await?;
        ungated(&run, &members).await?;
        let mut journal = Journal::acquire(run.fleet.hub("lander"), "demo", "restart", TTL).await?;
        let remote = run.fleet.rig.restart().await?;
        assert!(journal.recover(&remote).await?.is_some());
        run.hub.cut(LANDED, cut);
        assert!(journal.finish(&remote).await.is_err());
        assert_eq!(landings(&run.hub).len(), cut);
        run.fleet.clock.advance(TTL);
        let (at, _) = edit(&run.fleet, |raw| {
            let accepted = raw["accepted"].as_object_mut().unwrap();
            accepted.remove("land-34").unwrap();
            accepted.remove("land-35").unwrap();
        })
        .await?;
        let run = run.restarted().await?;
        done(renewal(&run.fleet, at).await?);
        assert_eq!(landings(&run.hub), [34, 35, 36]);
        let events = stated(&run.hub, LANDED);
        let later = &events[0].body["train_remaining"]["members"];
        if cut == 0 {
            assert!(later[0].get("request").is_none());
        } else {
            assert_eq!(later[0]["request"], "land-35");
        }
        assert_eq!(later[1]["request"], "land-36");
        for (event, member) in events.iter().zip(&members) {
            assert_eq!(
                event.env.about.as_ref().unwrap().issue,
                Some(member.pr - 22)
            );
            assert_eq!(event.body["judged"]["rule"]["id"], "restore");
            assert_eq!(event.body["units"], json!([]));
        }
        run.running.stop().await?;
    }
    Ok(())
}

pub(super) async fn flow_needs(run: &Run, needs: &[&str]) -> Result<()> {
    let file = run.fleet.dir.path().join("host.toml");
    let text = std::fs::read_to_string(&file)?;
    std::fs::write(file, text.replace("[lander]", "[lander]\nwrite_v5=true"))?;
    let rules = run.fleet.hub("rules");
    let key = "doc.rules.rules";
    let mut doc = rules.doc_get(key).await?.unwrap();
    doc.value["flow"] =
        json!([{"id":"quick","steps":{"join":{"needs":[]},"land":{"needs":needs}}}]);
    rules.doc_update(key, doc.value, doc.revision).await?;
    Ok(())
}

/// The tier of the second is needed only to land, so it joins. The train passes and is held
/// for it, and the status says what it needs.
#[tokio::test]
async fn a_joined_member_below_its_tier_is_told_the_minimum_while_its_train_is_held() -> Result<()>
{
    let run = live::second_below_its_tier().await?;
    flow_needs(&run, &["pull-request", "tested"]).await?;
    assert!(!run.lander.exercise_train("demo").await?);
    let batch = live::second_told_its_minimum(&run).await?;
    assert!(batch.starts_with("train member 2 of 2 on "));
    let tip = live::saved_tip(&run).await?;
    assert_eq!(tip.pr, 35);
    pass_tip(&run, &tip).await?;
    run.lander.exercise_train("demo").await?;
    live::second_told_its_minimum(&run).await?;
    let held = |pr| {
        let last = told(&run.hub, pr).pop().unwrap();
        last.body
            .to_string()
            .contains("train gate passed, waiting for landing proofs")
    };
    assert!(held(34) && held(35));
    // The same gate still stands on the prefix, and nothing landed.
    assert_eq!(live::saved_tip(&run).await?, tip);
    assert!(landings(&run.hub).is_empty());
    run.running.stop().await?;
    Ok(())
}

pub(super) async fn waive_tests(run: &Run, pr: u64) -> Result<()> {
    flow_needs(run, &["tested"]).await?;
    waive_test_need(run, pr).await
}

pub(super) async fn waive_test_need(run: &Run, pr: u64) -> Result<()> {
    let rules = run.fleet.hub("rules");
    let key = "doc.rules.rules";
    let mut doc = rules.doc_get(key).await?.unwrap();
    let now = run.fleet.clock.now();
    let head = run.fleet.on(&format!("refs/pull/{pr}/head")).await?;
    doc.value["waivers"] = json!({"incident":{
        "repo":"demo","issue":pr - 22,"head":head,"proof":"tested",
        "until":utc_stamp(now + seconds(86400)),
        "set":{"by":"operator","at":utc_stamp(now),"rev":1,"reason":"incident"}
    }});
    rules.doc_update(key, doc.value, doc.revision).await?;
    Ok(())
}

#[tokio::test]
async fn a_missing_unit_recipe_splits_a_mixed_gate_in_either_order() -> Result<()> {
    for first in [true, false] {
        let mut files = ["units/rules/src/a", "units/demo/src/b"];
        if !first {
            files.reverse();
        }
        let manifest = (
            "units/rules/unit.toml",
            "name='rules'\nplatforms=['linux-x86_64']\n",
        );
        let rig = rig_with(&[manifest], &[(files[0], "2\n")]).await?;
        let run = asked_of(set_up(rig, Work::Silent, 6).await?, &files, "").await?;
        caught_up(&run).await?;
        live::enable(&run, 16, 4)?;
        waive_tests(&run, if first { 34 } else { 35 }).await?;
        let plan = run.lander.preview_unit_plan("demo").await?;
        if first {
            assert!(plan.is_empty());
            assert!(run.lander.exercise_train("demo").await?);
            assert_eq!(landings(&run.hub), [34]);
        } else {
            assert_eq!(plan.len(), 1);
            assert_eq!(plan[0].1.body["unit"], "demo");
        }
        run.running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn removing_a_manifest_lands_without_announcing_the_removed_unit() -> Result<()> {
    let path = "units/demo/unit.toml";
    let mut rig = rig_with(&CHECKS, &[("units/demo/src/a", "2\n")]).await?;
    let ws = &rig.primary;
    let base = &rig.staged.main;
    let removal = format!("0 {}\t{path}\0", "0".repeat(40));
    let head = with_index_row(ws, base, removal.as_bytes(), "remove unit").await?;
    for name in [SOURCE, "refs/pull/34/head"] {
        ws.run_checked(&["update-ref", name, &head], None, None)
            .await?;
    }
    rig.staged = rig.remote.stage(34, base, &head, Time::UNIX_EPOCH).await?;
    let run = asked_of(set_up(rig, Work::Silent, 6).await?, &[path], "").await?;
    caught_up(&run).await?;
    flow_needs(&run, &[]).await?;
    assert!(run.lander.exercise_train("demo").await?);
    let event = stated(&run.hub, LANDED).pop().unwrap();
    assert_eq!(event.body["units"], json!([]));
    run.running.stop().await?;
    Ok(())
}

async fn first_review_pending(files: &[&str], stacked: bool) -> Result<(Run, Vec<Draft>)> {
    let rig = super::super::super::repository::change("", None, &[files[0]]).await?;
    let set = set_up(rig, Work::Silent, 6).await?;
    Fleet::rows(
        set.0.dir.path(),
        "[github.gate.demo.units.repository]\nverdicts=['linux-x86_64']\n",
    )?;
    let parent = stacked.then(|| set.0.rig.staged.head.clone());
    split_asks_with_parent(set, files, "evt.roles.receipt", 0, None, parent.as_deref()).await
}

async fn waiting_for_first_review(files: &[&str], stacked: bool, reverse: bool) -> Result<Run> {
    let (run, mut asks) = first_review_pending(files, stacked).await?;
    if reverse {
        asks.reverse();
    }
    for ask in asks {
        trial::accepted(&run, ask).await?;
    }
    caught_up(&run).await?;
    Ok(run)
}

#[tokio::test]
async fn a_gate_free_review_wait_leaves_independent_members_ready() -> Result<()> {
    for stacked in [false, true] {
        // The second change either overlaps the first on a separate branch
        // or carries it in its history. Only the third can land.
        let files = ["src/a", if stacked { "src/b" } else { "src/a" }, "src/c"];
        let run = waiting_for_first_review(&files, stacked, false).await?;
        live::enable(&run, 16, 4)?;
        flow_needs(&run, &["reviewed"]).await?;
        assert!(run.lander.exercise_train("demo").await?);
        assert_eq!(landings(&run.hub), [36]);
        assert!(stated(&run.hub, GATE).is_empty());
        run.running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn an_earlier_descendant_waits_for_its_ancestors_review() -> Result<()> {
    for missing in [false, true] {
        descendant_first(missing).await?;
    }
    Ok(())
}

fn enable_compiles(run: &Run) -> Result<()> {
    enable_length(run, 2)
}

fn enable_length(run: &Run, length: usize) -> Result<()> {
    live::enable(run, 16, 4)?;
    let file = run.fleet.dir.path().join("host.toml");
    let mut text = std::fs::read_to_string(&file)?;
    text.push_str(&format!(
        "\n[lander.compile_ahead.demo]\nlength={length}\nat_once=3\n"
    ));
    std::fs::write(file, text)?;
    Ok(())
}

#[tokio::test]
async fn one_round_refuses_fifteen_train_conflicts_and_gates_ten_members() -> Result<()> {
    // Every head fits published main. Only the first edit of a path fits the train.
    let paths: Vec<_> = (0..10).map(|i| format!("units/demo/src/file{i}")).collect();
    let mut files = Vec::new();
    let mut members = Vec::new();
    let mut conflicts = Vec::new();
    for (i, path) in paths.iter().enumerate() {
        let member = 34 + files.len() as u64;
        members.push(member);
        files.push(path.as_str());
        for _ in 0..(1 + i % 2) {
            conflicts.push((34 + files.len() as u64, member));
            files.push(path.as_str());
        }
    }
    let rig = rig_with(
        &[
            (
                "units/demo/recipe.toml",
                "[[step]]\nname='compile'\nrun='build'\n",
            ),
            (
                "units/demo/tests.toml",
                "[[step]]\nname='unit'\nrun='test'\n",
            ),
        ],
        &[(files[0], "2\n")],
    )
    .await?;
    let run = asked_of(set_up(rig, Work::Silent, 6).await?, &files, "").await?;
    caught_up(&run).await?;
    // The last three issue numbers overlap the first three pull numbers.
    // Refresh their risk evidence after all issue events are in.
    for pr in 34..=36 {
        let head = run.fleet.on(&format!("refs/pull/{pr}/head")).await?;
        run.fleet.adaptor.refresh(pr, &head, None).await?;
    }
    enable_length(&run, 10)?;
    run.lander.exercise_round("demo").await?;

    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap();
    let gate = saved.value["train_gate"]["members"].as_array().unwrap();
    let refusals = stated(&run.hub, REFUSED);
    assert_eq!(refusals.len(), 15);
    for (event, (pr, member)) in refusals.iter().zip(conflicts) {
        assert_eq!(event.body["kind"], "CONFLICT");
        assert_eq!(event.body["request"], format!("land-{pr}"));
        assert_eq!(
            event.body["line"],
            format!("demo#{pr}: conflicts with #{member} in the train CONFLICT")
        );
        let admission = gate
            .iter()
            .find(|m| m["staged"]["pr"] == member)
            .expect("missing blocking admission");
        assert_eq!(
            event.body["blocking_member"],
            json!({
                "pr": admission["staged"]["pr"],
                "head": admission["staged"]["head"],
                "request": admission["request"],
            })
        );
    }
    assert_eq!(gate.len(), 10);
    for (i, pr) in members.into_iter().enumerate() {
        assert_eq!(gate[i]["staged"]["pr"], pr);
        assert_eq!(
            told(&run.hub, pr).last().unwrap().body["queue"],
            json!({"place":i+1,"of":10})
        );
    }
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn compiling_a_descendant_keeps_its_unreviewed_ancestor_in_the_queue() -> Result<()> {
    let run = waiting_for_first_review(&["src/a", "src/b"], true, true).await?;
    enable_compiles(&run)?;
    flow_needs(&run, &["reviewed"]).await?;
    remove_first_risk(&run).await?;
    for missing in [true, false] {
        if !missing {
            restore_first_risk(&run).await?;
        }
        live::idle(&run).await;
        let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap();
        assert_eq!(
            saved.value["review_wait"]["excluded"]["land-35"],
            json!(["land-34"])
        );
        assert!(stated(&run.hub, REFUSED).is_empty());
        assert!(gates(&run.hub).is_empty());
        assert!(landings(&run.hub).is_empty());
    }
    run.running.stop().await?;
    Ok(())
}

async fn pinned_compile(files: &[&str]) -> Result<(Run, Staged, Vec<Draft>)> {
    let recipe = "[[step]]\nname='compile'\nrun='build'\n";
    let tests = "[[step]]\nname='unit'\nrun='test'\n";
    let rig = rig_with(
        &[
            ("units/demo/recipe.toml", recipe),
            ("units/demo/tests.toml", tests),
        ],
        &[(files[0], "2\n")],
    )
    .await?;
    let set = set_up(rig, Work::Silent, 6).await?;
    let (run, later) = split_asks(set, files, "", 1, None).await?;
    caught_up(&run).await?;
    enable_compiles(&run)?;
    flow_needs(&run, &["tested"]).await?;
    live::idle(&run).await;
    let tip = live::saved_tip(&run).await?;
    assert_eq!(tip.pr, 34);
    assert_eq!(gates(&run.hub).len(), 1);
    Ok((run, tip, later))
}

/// hgl-ai#7195: all that #35 changes is in #34, which is pinned before #35 is asked for. No
/// gate was formed without #35 yet. The compile behind the gate goes without it.
#[tokio::test]
async fn a_member_that_the_compile_ahead_leaves_out_says_why() -> Result<()> {
    const PLAN: &str = "repo='demo'\n[[step]]\nname='unit'\nrun='test'\n";
    let mut rig = super::super::super::repository::change_with(PLAN, "", None, &["src/a"]).await?;
    let ws = &rig.primary;
    let recipe = "repo='demo'\n[[step]]\nname='compile'\nrun='build'\n";
    let base = with_text(ws, &rig.staged.main, "recipe.toml", recipe).await?;
    let head = with_text(ws, &base, "src/a", "new\n").await?;
    let head = with_text(ws, &head, "src/x", "new\n").await?;
    for (name, to) in [(MAIN, &base), (SOURCE, &head), ("refs/pull/34/head", &head)] {
        ws.run_checked(&["update-ref", name, to], None, None)
            .await?;
    }
    rig.staged = rig.remote.stage(34, &base, &head, Time::UNIX_EPOCH).await?;
    let files = ["src/a", "src/x"];
    let (run, later) = repository_rig(rig, &files, 1, Work::Silent, Some("src/x")).await?;
    enable_compiles(&run)?;
    live::idle(&run).await;
    let tip = live::saved_tip(&run).await?;
    assert_eq!(tip.pr, 34);
    for ask in later {
        trial::accepted(&run, ask).await?;
    }
    caught_up(&run).await?;
    run.until(|hub| {
        told(hub, 35).last().is_some_and(|m| {
            let why = row(m, 5).1;
            why.contains("its merge changes nothing") && why.contains("preceding train")
        })
    })
    .await?;
    assert_eq!(live::saved_tip(&run).await?, tip);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_mixed_successor_compiles_both_prefixes_in_either_waiver_order() -> Result<()> {
    for waived in [35, 36] {
        let files = ["units/demo/src/a", "units/demo/src/b", "units/demo/src/c"];
        let (run, tip, later) = pinned_compile(&files).await?;
        waive_test_need(&run, waived).await?;
        for ask in later {
            trial::accepted(&run, ask).await?;
        }
        caught_up(&run).await?;
        run.until_or_refused(|hub| gates(hub).len() >= 3).await?;
        assert!(stated(&run.hub, REFUSED).is_empty());
        assert_eq!(live::saved_tip(&run).await?, tip);
        let mut requests = gates(&run.hub);
        requests.sort_unstable();
        assert_eq!(
            requests,
            [(34, tip.main), (35, tip.merge.clone()), (36, tip.merge)]
        );
        assert!(landings(&run.hub).is_empty());
        run.running.stop().await?;
    }
    Ok(())
}

/// hgl-ai#7597: a rule turns compiling ahead off, or the builder refuses its plan. The group
/// goes on with one whole build, and nothing is compiled ahead again.
#[tokio::test]
async fn a_group_goes_on_with_one_build_when_compiling_ahead_ends() -> Result<()> {
    for refused in [false, true] {
        let (run, tip, _) = pinned_compile(&["units/demo/src/a"]).await?;
        let kept = stated(&run.hub, GATE);
        assert!(kept.iter().all(|m| m.body["compile_only"].is_object()));
        if refused {
            let builder = run.fleet.hub("builder");
            for m in &kept {
                let record = json!({
                    "id":m.body["id"], "status":"not-run", "not_run_cause":"invalid-request",
                    "reason":"recipe: no test executable producer",
                    "asked":{"request":{"env":{"id":m.env.id},"body":m.body}}
                });
                let key = format!("doc.builder.build.{}", m.body["id"].as_str().unwrap());
                builder.doc_create(&key, record).await?;
            }
        } else {
            let rules = run.fleet.hub("rules");
            let key = "doc.rules.rules";
            let mut doc = rules.doc_get(key).await?.unwrap();
            doc.value["lander"]["compile_ahead"] = json!({"demo":"off"});
            rules.doc_update(key, doc.value, doc.revision).await?;
        }
        run.fleet.clock.advance(seconds(RETRY + 1));
        let whole = |hub: &MemoryHub| {
            let mut all = stated(hub, GATE);
            all.retain(|m| m.body["compile_only"].is_null());
            all
        };
        run.until(|hub| !whole(hub).is_empty()).await?;
        live::idle(&run).await;
        let heads = whole(&run.hub);
        assert!(heads.iter().all(|m| m.body["head"] == tip.merge));
        assert_eq!(stated(&run.hub, GATE).len(), kept.len() + heads.len());
        let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
        assert_eq!(saved["compile_ahead"]["stopped"].is_object(), refused);
        run.running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn flow_compiles_past_a_conflicting_middle_head_on_the_pinned_tip() -> Result<()> {
    let files = ["units/demo/src/a", "units/demo/src/a", "units/demo/src/b"];
    let (run, tip, later) = pinned_compile(&files).await?;
    for ask in later {
        trial::accepted(&run, ask).await?;
    }
    caught_up(&run).await?;
    run.until(|hub| gates(hub).len() >= 2).await?;
    let refused = stated(&run.hub, REFUSED);
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].body["request"], "land-35");
    assert_eq!(live::saved_tip(&run).await?, tip);
    assert_eq!(gates(&run.hub), [(34, tip.main), (36, tip.merge)]);
    assert!(
        stated(&run.hub, GATE)
            .iter()
            .all(|m| m.body["compile_only"]["keep"].is_object())
    );
    assert!(landings(&run.hub).is_empty());
    run.running.stop().await?;
    Ok(())
}

async fn remove_first_risk(run: &Run) -> Result<()> {
    let forge = run.fleet.hub("forge");
    let key = "doc.forge.risk.demo.34";
    let risk = forge.doc_get(key).await?.unwrap();
    forge.doc_delete(key, risk.revision).await?;
    Ok(())
}

async fn restore_first_risk(run: &Run) -> Result<()> {
    run.fleet
        .adaptor
        .refresh(34, &run.fleet.rig.staged.head, None)
        .await?;
    Ok(())
}

async fn supply_first_review(run: &Run) -> Result<()> {
    let mut facts = run.fleet.facts().await?;
    facts.retain(|m| m.env.kind == "evt.roles.receipt");
    run.fleet.publish(&facts).await?;
    caught_up(run).await
}

#[tokio::test]
async fn restored_risk_allows_testing_while_review_is_pending() -> Result<()> {
    let run = waiting_for_first_review(&["src/a"], false, false).await?;
    live::enable(&run, 16, 4)?;
    flow_needs(&run, &["reviewed", "tested"]).await?;
    remove_first_risk(&run).await?;
    assert!(!run.lander.exercise_train("demo").await?);
    assert!(trial::requests(&run).is_empty());

    restore_first_risk(&run).await?;
    assert!(!run.lander.exercise_train("demo").await?);
    assert_eq!(trial::requests(&run).len(), 1);
    let tip = live::saved_tip(&run).await?;
    answer_at(&run, &tip, PASS, 1).await?;
    assert!(!run.lander.exercise_train("demo").await?);
    assert!(attempts(&run.fleet.rig.primary).is_empty());

    supply_first_review(&run).await?;
    assert!(run.lander.exercise_train("demo").await?);
    assert_eq!(landings(&run.hub), [34]);
    run.running.stop().await?;
    Ok(())
}

async fn descendant_first(missing: bool) -> Result<()> {
    let run = waiting_for_first_review(&["src/a", "src/b"], true, true).await?;
    live::enable(&run, 16, 4)?;
    flow_needs(&run, &["reviewed"]).await?;
    if missing {
        remove_first_risk(&run).await?;
    }
    // The first look reaches the ancestor through a prefix conflict.
    // The next look must respect the saved dependency in reverse order.
    for round in 0..2 {
        if missing && round == 1 {
            restore_first_risk(&run).await?;
        }
        assert_descendant_waits(&run).await?;
    }
    supply_first_review(&run).await?;
    assert!(run.lander.exercise_train("demo").await?);
    assert_eq!(landings(&run.hub), [34]);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_passed_gate_waits_for_a_newly_queued_ancestor() -> Result<()> {
    let (run, asks) = first_review_pending(&["src/a", "src/b"], true).await?;
    let [ancestor, descendant]: [Draft; 2] = asks.try_into().unwrap();
    live::enable(&run, 16, 4)?;
    flow_needs(&run, &["reviewed", "tested"]).await?;
    waive_test_need(&run, 34).await?;
    trial::accepted(&run, descendant).await?;
    caught_up(&run).await?;
    assert!(!run.lander.exercise_train("demo").await?);
    let tip = live::saved_tip(&run).await?;
    assert_eq!(tip.pr, 35);
    answer_at(&run, &tip, PASS, 1).await?;
    trial::accepted(&run, ancestor).await?;
    caught_up(&run).await?;
    assert_descendant_waits(&run).await?;
    run.running.stop().await?;
    Ok(())
}

async fn assert_descendant_waits(run: &Run) -> Result<()> {
    assert!(!run.lander.exercise_train("demo").await?);
    assert!(attempts(&run.fleet.rig.primary).is_empty());
    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap();
    assert_eq!(
        saved.value["review_wait"]["excluded"]["land-35"],
        json!(["land-34"])
    );
    Ok(())
}

#[tokio::test]
async fn expiry_releases_a_single_even_when_review_is_required_to_join() -> Result<()> {
    let run = waiting_for_first_review(&["src/a"], false, false).await?;
    waive_tests(&run, 34).await?;
    let rules = run.fleet.hub("rules");
    let key = "doc.rules.rules";
    let mut doc = rules.doc_get(key).await?.unwrap();
    let now = run.fleet.clock.now();
    let until = utc_stamp(now + seconds(1));
    doc.value["flow"][0]["steps"] = json!({
        "join":{"needs":["reviewed"]}, "land":{"needs":["no-hold","tested"]}
    });
    doc.value["waivers"]["incident"]["until"] = json!(until);
    doc.value["freezes"] = json!({"demo":{
        "by":"owner","reason":"release","at":utc_stamp(now),"until":until
    }});
    rules.doc_update(key, doc.value, doc.revision).await?;
    assert!(!run.lander.exercise_train("demo").await?);
    let held = told(&run.hub, 34).pop().unwrap();
    assert!(row(&held, 7).1.contains("repository frozen"));
    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap();
    assert_eq!(
        saved.value["review_wait"]["excluded"]["land-34"],
        json!(["land-34"])
    );
    assert!(stated(&run.hub, GATE).is_empty());
    run.fleet.clock.advance(seconds(1));
    assert!(!run.lander.exercise_train("demo").await?);
    assert!(!stated(&run.hub, GATE).is_empty());
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_contract_without_a_test_row_still_needs_the_designer_read() -> Result<()> {
    let path = "contracts/a.json";
    let rig = rig_with(&CHECKS, &[(path, "2\n")]).await?;
    let run = asked_of(set_up(rig, Work::Silent, 6).await?, &[path], "").await?;
    caught_up(&run).await?;
    flow_needs(&run, &["pull-request"]).await?;
    assert!(!run.lander.exercise_train("demo").await?);
    let status = told(&run.hub, 34).pop().unwrap();
    assert!(
        row(&status, 1)
            .1
            .contains("designer's read of the contract"),
        "{status:?}"
    );
    assert!(attempts(&run.fleet.rig.primary).is_empty());
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn multiple_deployments_hold_only_that_member_before_dispatch() -> Result<()> {
    let files = units::FILES;
    let rig = rig_with(&CHECKS, &[(files[0], "2\n"), (files[1], "2\n")]).await?;
    held_deployment(rig, "multiple deployments").await
}

#[tokio::test]
async fn invalid_manifest_platforms_hold_only_that_member_before_dispatch() -> Result<()> {
    let rig = rig_with(
        &CHECKS,
        &[("units/demo/unit.toml", "name='demo'\nplatforms=['bogus']\n")],
    )
    .await?;
    held_deployment(rig, "invalid deployment unit or platforms").await
}

async fn held_deployment(rig: Rig, why: &str) -> Result<()> {
    let files = units::FILES;
    let run = asked_of(
        set_up(rig, Work::Silent, 6).await?,
        &[files[0], files[2]],
        "",
    )
    .await?;
    caught_up(&run).await?;
    flow_needs(&run, &[]).await?;
    let admitted = run.lander.preview_train("demo").await?;
    assert_eq!(admitted.iter().map(|m| m.pr).collect::<Vec<_>>(), [35]);
    let status = told(&run.hub, 34).pop().unwrap();
    assert!(row(&status, 1).1.contains(why), "{status:?}");
    assert!(run.lander.exercise_train("demo").await?);
    assert_eq!(landings(&run.hub), [35]);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn mark_only_renewal_keeps_the_merged_platforms_without_test_verdicts() -> Result<()> {
    let path = units::FILES[0];
    let rig = rig_with(&CHECKS, &[(path, "2\n")]).await?;
    let run = asked_of(set_up(rig, Work::Silent, 6).await?, &[path], "").await?;
    caught_up(&run).await?;
    flow_needs(&run, &[]).await?;
    Fleet::rows(
        run.fleet.dir.path(),
        "[github.gate.demo.units.demo]\nverdicts=[]\n",
    )?;
    run.hub.cut(LANDED, 0);
    assert!(run.lander.exercise_train("demo").await.is_err());
    assert!(landings(&run.hub).is_empty());
    let mut expected = Value::Null;
    let (at, _) = edit(&run.fleet, |raw| {
        expected = raw["attempt"]["unit"].clone();
        raw["attempt"] = Value::Null;
    })
    .await?;
    assert_eq!(
        expected,
        json!({"unit":"demo","platforms":["linux-x86_64"]})
    );
    let run = run.restarted().await?;
    done(renewal(&run.fleet, at).await?);
    let event = stated(&run.hub, LANDED).pop().unwrap();
    assert_eq!(event.body["units"], json!([expected]));
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_host_pause_after_saving_stops_an_individual_flow_push() -> Result<()> {
    use super::super::super::queue_renew::held_at;
    let (run, _) = repository(&["src/a"], 1).await?;
    flow_needs(&run, &[]).await?;
    {
        let mut round = std::pin::pin!(live::idle(&run));
        let saved = held_at(
            &run.hub,
            round.as_mut(),
            &format!("wrote:{KEY}"),
            super::super::super::saved,
        )
        .await;
        run.fleet.figures(&format!(
            "batch=0\nretry_seconds={RETRY}\nlease_seconds={}",
            3 * RETRY
        ))?;
        saved.open();
        round.await;
    }
    assert!(attempts(&run.fleet.rig.primary).is_empty());
    assert!(landings(&run.hub).is_empty());
    figure(&run.fleet, 6)?;
    run.until(|h| !landings(h).is_empty()).await?;
    assert_eq!(landings(&run.hub), [34]);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn an_empty_row_lands_without_gate_paths_or_platforms() -> Result<()> {
    let (run, _) = repository(&["src/a"], 1).await?;
    flow_needs(&run, &[]).await?;
    Fleet::rows(
        run.fleet.dir.path(),
        "[github.gate.demo.units.repository]\npaths=['other/']\nverdicts=[]\n",
    )?;
    run.until(|h| !landings(h).is_empty()).await?;
    assert_eq!(landings(&run.hub), [34]);
    assert!(stated(&run.hub, GATE).is_empty());
    let event = stated(&run.hub, LANDED).pop().unwrap();
    assert_eq!(event.body["units"], json!([]));
    assert_eq!(
        event.body["judged"]["exceptions"].as_array().unwrap().len(),
        7
    );
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn repeating_a_gate_free_refusal_reports_the_next_action_after_settlement() -> Result<()> {
    let (run, _) = repository(&["src/a"], 1).await?;
    flow_needs(&run, &[]).await?;
    let hooks = run.fleet.rig.primary.path().join("hooks");
    for action in ["wait, then judge again", "ask the operator"] {
        std::fs::write(
            hooks.join("refuse"),
            "hgl-refused {\"nonce\":\"NONCE\",\"reason\":\"member 34: no-hold refused\"}\n",
        )?;
        assert!(run.lander.exercise_train("demo").await.is_err());
        let status = told(&run.hub, 34).pop().unwrap();
        let (_, why) = row(&status, 9);
        assert!(why.contains(action) && why.contains("no-hold"), "{why}");
        assert!(stated(&run.hub, REFUSED).is_empty());
        assert!(landings(&run.hub).is_empty());
    }
    assert!(run.lander.exercise_train("demo").await?);
    assert_eq!(landings(&run.hub), [34]);
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_flow_push_saves_each_exception_and_never_requests_omitted_tests() -> Result<()> {
    for count in [1, 2] {
        let (run, _) = repository(&["src/a", "src/b"][..count], count).await?;
        if count == 2 {
            live::enable(&run, 16, 4)?;
        }
        let file = run.fleet.dir.path().join("host.toml");
        let text = std::fs::read_to_string(&file)?;
        std::fs::write(
            file,
            text.replace("[lander]", "[lander]\nwrite_v5=true\nhold_labels=[]"),
        )?;
        let rules = run.fleet.hub("rules");
        let key = "doc.rules.rules";
        let mut doc = rules.doc_get(key).await?.unwrap();
        let until = utc_stamp(run.fleet.clock.now() + seconds(3600));
        let set = json!({"by":"operator","at":utc_stamp(run.fleet.clock.now()),"rev":1,"reason":"incident"});
        doc.value["flow"] = json!([{"id":"fast","set":set,"steps":{"join":{"needs":[]},"land":{"needs":["reviewed"]}}}]);
        doc.value["waivers"] = json!({"first":{"repo":"demo","issue":12,"head":run.fleet.rig.staged.head,
            "proof":"reviewed","until":until,"set":set}});
        let revision = rules.doc_update(key, doc.value, doc.revision).await?;
        run.until(|h| landings(h).len() == count).await?;
        assert!(stated(&run.hub, GATE).is_empty());
        let sent = attempts(&run.fleet.rig.primary);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["v"], 5);
        let land = &sent[0]["land"];
        assert_eq!(land["rules_rev"], revision.0);
        assert!(land.get("gate").is_none() && land.get("hold_labels").is_none());
        let events = stated(&run.hub, LANDED);
        for (i, event) in events.iter().enumerate() {
            let member = &land["members"][i];
            assert_eq!(member["issue"], 12 + i as u64);
            let review = &member["judged"]["needs"][0];
            assert_eq!(review.get("waiver").is_some(), i == 0);
            assert_eq!(review.get("proof").is_some(), i != 0);
            let audit = &event.body["judged"];
            assert_eq!(audit["rule"]["needs"], json!(["reviewed"]));
            let exceptions = audit["exceptions"].as_array().unwrap();
            assert!(
                exceptions
                    .iter()
                    .any(|e| e["proof"] == "tested" && e["kind"] == "omitted")
            );
            assert_eq!(
                exceptions
                    .iter()
                    .any(|e| e["kind"] == "waived" && e["until"] == until),
                i == 0
            );
        }
        run.running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn changing_rules_or_expiring_the_waiver_after_saving_prevents_the_push() -> Result<()> {
    use super::super::super::queue_renew::held_at;
    for expire in [false, true] {
        let (run, _) = repository(&["src/a"], 1).await?;
        let file = run.fleet.dir.path().join("host.toml");
        let text = std::fs::read_to_string(&file)?;
        std::fs::write(file, text.replace("[lander]", "[lander]\nwrite_v5=true"))?;
        let rules = run.fleet.hub("rules");
        let key = "doc.rules.rules";
        let mut doc = rules.doc_get(key).await?.unwrap();
        let now = run.fleet.clock.now();
        doc.value["flow"] =
            json!([{"id":"quick","steps":{"join":{"needs":[]},"land":{"needs":["tested"]}}}]);
        doc.value["waivers"] = json!({"first":{"repo":"demo","issue":12,"head":run.fleet.rig.staged.head,
            "proof":"tested","until":utc_stamp(now+seconds(1)),
            "set":{"by":"operator","at":utc_stamp(now),"rev":1,"reason":"incident"}}});
        let rev = rules
            .doc_update(key, doc.value.clone(), doc.revision)
            .await?;
        {
            let look = run.lander.exercise_train("demo");
            tokio::pin!(look);
            let gate = held_at(
                &run.hub,
                look.as_mut(),
                &format!("wrote:{KEY}"),
                super::super::super::saved,
            )
            .await;
            if expire {
                run.fleet.clock.advance(seconds(1));
            } else {
                doc.value["waivers"] = json!({});
                rules.doc_update(key, doc.value, rev).await?;
            }
            gate.open();
            assert!(look.await.is_err());
        }
        assert!(attempts(&run.fleet.rig.primary).is_empty());
        assert!(landings(&run.hub).is_empty());
        assert!(stated(&run.hub, REFUSED).is_empty());
        assert!(!run.lander.exercise_train("demo").await?);
        assert!(!stated(&run.hub, GATE).is_empty());
        run.running.stop().await?;
    }
    Ok(())
}
