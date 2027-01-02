//! The gate by the owner's rows: a repository without `units/`, the paths
//! outside them, and settings that do not fit the repository (hgl-ai#3543).
use super::*;
use hgl_ai_lander::builds::Change;

pub(super) const ONLY: &str = "[github.gate.demo.units.repository]\nverdicts=['linux-x86_64']\n";
const DEMO: &str = "[github.gate.demo.units.demo]\nverdicts=['linux-x86_64']\n";
const PAUSED: &str = "no build yet: new repository gates are held (figures.batch is 0)";

/// A child of this commit with one more file.
async fn with_file(ws: &GitWorkspace, parent: &str, path: &str) -> Result<String> {
    with_text(ws, parent, path, "new\n").await
}

/// A child of this commit with this text at this path.
pub(super) async fn with_text(
    ws: &GitWorkspace,
    parent: &str,
    path: &str,
    text: &str,
) -> Result<String> {
    let blob = ws
        .run_checked(
            &["hash-object", "-w", "--stdin"],
            None,
            Some(text.as_bytes()),
        )
        .await?;
    let entry = format!("100644,{},{path}", blob.trim());
    ws.run_checked(&["read-tree", parent], None, None).await?;
    ws.run_checked(
        &["update-index", "--add", "--cacheinfo", &entry],
        None,
        None,
    )
    .await?;
    let tree = ws.run_checked(&["write-tree"], None, None).await?;
    let who = CommitIdentity {
        name: "test".into(),
        email: "test@example.invalid".into(),
    };
    ws.commit_tree(tree.trim(), &[parent], path, &who, Time::UNIX_EPOCH)
        .await
}

/// `main` with one more file if named, and a head that adds these.
pub(super) async fn change(dir: &str, main: Option<&str>, files: &[&str]) -> Result<Rig> {
    change_with(TESTS, dir, main, files).await
}

pub(super) async fn change_with(
    tests: &str,
    dir: &str,
    main: Option<&str>,
    files: &[&str],
) -> Result<Rig> {
    let mut r = Rig::new().await?;
    let ws = r.primary.clone();
    let base = [("a", "1\n"), ("tests.toml", tests)];
    let mut base = unit_commit(&ws, &[], dir, &base).await?;
    if let Some(path) = main {
        base = with_file(&ws, &base, path).await?;
    }
    let mut head = base.clone();
    for path in files {
        head = with_file(&ws, &head, path).await?;
    }
    for (name, to) in [(MAIN, &base), (SOURCE, &head), ("refs/pull/34/head", &head)] {
        ws.run_checked(&["update-ref", name, to], None, None)
            .await?;
    }
    r.staged = r.remote.stage(34, &base, &head, Time::UNIX_EPOCH).await?;
    Ok(r)
}

async fn asked(rig: Rig, units: &str) -> Result<(Fleet, MemoryHub, Arc<Lander>, Running)> {
    played(rig, units, Work::Pass).await
}

async fn played(
    rig: Rig,
    units: &str,
    work: Work,
) -> Result<(Fleet, MemoryHub, Arc<Lander>, Running)> {
    let (fleet, hub) = set_up(rig, units, work).await?;
    let (lander, running) = begin(&fleet).await?;
    Ok((fleet, hub, lander, running))
}

pub(super) async fn set_up(rig: Rig, units: &str, work: Work) -> Result<(Fleet, MemoryHub)> {
    let clock = ScriptedClock::at_epoch();
    let hub = memory(clock.clone());
    let of = hub.clone();
    let connect: Connect = Box::new(move |who| Arc::new(of.connect(who)));
    Ok((Fleet::of(connect, clock, work, rig, units).await?, hub))
}

/// The change is ready to land, and its landing is asked for.
pub(super) async fn begin(fleet: &Fleet) -> Result<(Arc<Lander>, Running)> {
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let reply = fleet.ask("coordinator", fleet.landing()).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    Ok((lander, running))
}

#[tokio::test]
async fn a_repository_without_units_lands_through_the_gate_of_its_root() -> Result<()> {
    let rig = change("", None, &["src/b", "kit/c"]).await?;
    let (fleet, hub, lander, running) = asked(rig, ONLY).await?;
    until(&lander, &hub, |hub| landed(hub) || ended(hub)).await;
    assert!(stated(&hub, REFUSED).is_empty());
    let event = &stated(&hub, LANDED)[0];
    assert_eq!(fleet.on(MAIN).await?, event.body["merge"]["merge_commit"]);
    assert_eq!(event.body["units"], json!([]));
    let gates = fleet.gates.lock().unwrap().clone();
    assert_eq!(gates.len(), 1);
    assert_eq!(gates[0].body["unit"], "repository");
    assert_eq!(gates[0].body["full"], false);
    let ready = stated(&hub, STATUS).pop().unwrap();
    assert_eq!(ready.body["outcome"], "ready");
    assert_eq!(ready.body["units"][0]["unit"], "repository");
    running.stop().await?;
    Ok(())
}

/// A turn that wrote nothing breaks the chain only where its head is not on main (#7309).
#[tokio::test]
async fn a_turn_that_wrote_nothing_has_to_be_at_a_commit_of_main() -> Result<()> {
    for on_main in [true, false] {
        let rig = change("", Some("later"), &["src/b"]).await?;
        let ws = rig.primary.clone();
        let older = ws.parents_of(&rig.staged.main).await?.remove(0);
        let at = match on_main {
            true => older,
            false => with_file(&ws, &older, "elsewhere").await?,
        };
        let (fleet, hub) = set_up(rig, ONLY, Work::Pass).await?;
        let facts = fleet.facts().await?;
        let mut idle = facts.into_iter().find(super::loss::is_turn).unwrap();
        idle.env.id = "idle".into();
        idle.body["id"] = json!("20261219T085000Z-host-a-impl-demo-12-1-9");
        idle.body["start_head"] = json!(at);
        idle.body["end_head"] = json!(at);
        fleet.publish(&[idle]).await?;
        let (lander, running) = begin(&fleet).await?;
        let broken = format!("the chain of turns breaks at {at}");
        let said = |hub: &MemoryHub| {
            let last = stated(hub, STATUS).pop();
            last.is_some_and(|m| m.body.to_string().contains(&broken))
        };
        until(&lander, &hub, |hub| landed(hub) || ended(hub) || said(hub)).await;
        assert_eq!((landed(&hub), said(&hub)), (on_main, !on_main));
        running.stop().await?;
    }
    Ok(())
}

/// The whole mark is saved before its push, so an answer that is lost settles by it.
#[tokio::test]
async fn a_scoped_single_names_its_task_and_settles_from_the_saved_mark() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    for lost in [false, true] {
        let rig = change("", None, &["src/b"]).await?;
        let clock = ScriptedClock::at_epoch();
        let idle = Arc::new(Idle::default());
        let hub = memory(Watched(clock.clone(), seconds(RETRY), idle.clone()));
        let of = hub.clone();
        let connect: Connect = Box::new(move |who| Arc::new(of.connect(who)));
        let fleet = Fleet::of(connect, clock, Work::Pass, rig, ONLY).await?;
        fleet.figures(&format!("retry_seconds={RETRY}"))?;
        fleet.scoped()?;
        if lost {
            let hook = fleet.rig.primary.path().join("hooks/post-receive");
            std::fs::write(
                &hook,
                "#!/bin/sh\ngrep -q refs/heads/main && kill -9 $PPID\n:\n",
            )?;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
        }
        let (lander, running) = begin(&fleet).await?;
        retried(&fleet, &lander, &hub, &idle, landed).await;
        let sent = attempts(&fleet.rig.primary);
        assert_eq!(sent.len(), 1);
        let land = &sent[0]["land"];
        assert_eq!(sent[0]["v"], 6);
        assert_eq!(land["repo"], "demo");
        assert_eq!((&land["pr"], &land["issue"]), (&json!(34), &json!(12)));
        let kept = hub.writes().into_iter().rfind(|w| w.name == KEY).unwrap();
        assert_eq!(kept.value["attempt"]["scoped"], sent[0]);
        // The receiver takes only work on the head and base that the mark names.
        let bounds = land["evidence"]["hub"].as_array().unwrap().iter();
        let work: Vec<_> = bounds
            .filter_map(|b| b["subject"].as_str()?.strip_prefix("$KV.doc_builder."))
            .collect();
        assert!(!work.is_empty());
        for key in work {
            let build = fleet
                .hub("lander")
                .doc_get(&format!("doc.builder.{key}"))
                .await?;
            let build = build.unwrap().value;
            assert_eq!(build["head"], land["head"]);
            assert_eq!(build["base_sha"], land["base"]);
        }
        assert_eq!(stated(&hub, LANDED).len(), 1);
        running.stop().await?;
    }
    Ok(())
}

/// The rule can be turned off at any time in a round. No scoped mark rests on the rules
/// that have it off. One that rests on those before is refused by the receiver, which the
/// forge of this test does not check.
#[tokio::test]
async fn no_scoped_mark_rests_on_rules_that_have_it_off() -> Result<()> {
    // At each read of the risk in turn, until the change lands before the next.
    let mut reads = 0;
    while scoped_until_read(reads).await? {
        reads += 1;
    }
    assert!(reads > 0);
    Ok(())
}

/// Turn the rule off while this read of the risk is held. `false`: there was none.
async fn scoped_until_read(after: usize) -> Result<bool> {
    const RULES: &str = "doc.rules.rules";
    let rig = change("", None, &["src/b"]).await?;
    let clock = ScriptedClock::at_epoch();
    let idle = Arc::new(Idle::default());
    let hub = memory(Watched(clock.clone(), seconds(RETRY), idle.clone()));
    let of = hub.clone();
    let connect: Connect = Box::new(move |who| Arc::new(of.connect(who)));
    let fleet = Fleet::of(connect, clock, Work::Pass, rig, ONLY).await?;
    fleet.figures(&format!("retry_seconds={RETRY}"))?;
    let rules = fleet.hub("rules");
    let set = async |on: bool| -> Result<u64> {
        let mut doc = rules.doc_get(RULES).await?.unwrap();
        doc.value["lander"]["write_scoped"] = json!(on);
        let revision = rules.doc_update(RULES, doc.value, doc.revision).await?;
        Ok(revision.0)
    };
    set(true).await?;
    let (lander, running) = begin(&fleet).await?;
    let point = "get:doc.forge.risk.demo.34";
    let mut read = hub.gate(point);
    let sent = || attempts(&fleet.rig.primary);
    let landing = async || {
        for _ in 0..WAITS {
            tokio::select! {
                biased;
                () = hub.until(landed) => return,
                () = idle.notified() => fleet.clock.advance(seconds(RETRY)),
            }
        }
        panic!("not landed");
    };
    let act = async {
        let reached = tokio::select! {
            biased;
            () = held_before(&hub, point, after, &mut read) => true,
            () = landing() => false,
        };
        if !reached {
            assert_eq!(sent().last().unwrap()["v"], 6);
            return Ok(false);
        }
        let off = set(false).await?;
        read.open();
        landing().await;
        for mark in sent().iter().filter(|a| a["v"] == 6) {
            let bounds = mark["land"]["evidence"]["hub"].as_array().unwrap();
            let rules = bounds
                .iter()
                .find(|b| b["subject"] == "$KV.doc_rules.rules")
                .unwrap();
            assert!(rules["after"].as_u64().unwrap() < off, "read {after}");
        }
        anyhow::Ok(true)
    };
    let reached = tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    };
    running.stop().await?;
    Ok(reached)
}

#[tokio::test]
async fn batch_zero_holds_a_repository_gate_until_reenabled() -> Result<()> {
    let rig = change("", None, &["src/b"]).await?;
    let (fleet, hub) = set_up(rig, ONLY, Work::Pass).await?;
    fleet.figures("batch=0")?;
    let (lander, running) = begin(&fleet).await?;
    until(&lander, &hub, |hub| {
        landed(hub) || ended(hub) || !stated(hub, STATUS).is_empty()
    })
    .await;
    let status = stated(&hub, STATUS).pop().unwrap();
    assert_eq!(row(&status, 5), ("missing", PAUSED));
    assert!(stated(&hub, GATE).is_empty());
    assert!(stated(&hub, REFUSED).is_empty());
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);

    fleet.figures("batch=1")?;
    // Joining the same ask wakes the lander. The original ask keeps its place.
    let reply = fleet
        .ask("coordinator", fleet.landing().id("join-34"))
        .await?;
    assert_eq!(reply.state, Said::Accepted);
    assert_eq!(
        reply.value,
        Some(json!({"request":"land-34","place":1,"of":1}))
    );
    until(&lander, &hub, |hub| landed(hub) || ended(hub)).await;
    assert!(landed(&hub));
    let ready = stated(&hub, STATUS).pop().unwrap();
    assert_eq!(ready.body["outcome"], "ready");
    assert_eq!(ready.body["request"], "land-34");
    assert_eq!(stated(&hub, GATE).len(), 1);
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn batch_zero_allows_gates_in_a_repository_with_named_units() -> Result<()> {
    let rig = change("", Some("units/demo/unit.toml"), &["docs/a"]).await?;
    let units = format!("{DEMO}{ONLY}paths=['docs/']\n");
    let (fleet, hub) = set_up(rig, &units, Work::Pass).await?;
    fleet.figures("batch=0")?;
    let (lander, running) = begin(&fleet).await?;
    until(&lander, &hub, |hub| {
        landed(hub)
            || ended(hub)
            || stated(hub, STATUS)
                .iter()
                .any(|m| row(m, 5).1.contains("figures.batch"))
    })
    .await;
    assert!(landed(&hub));
    assert_eq!(fleet.gates.lock().unwrap()[0].body["unit"], "repository");
    running.stop().await?;
    Ok(())
}

async fn second_ask(fleet: &Fleet, facts: &[Message]) -> Result<Draft> {
    let s = &fleet.rig.staged;
    let ws = &fleet.rig.primary;
    let head = with_file(ws, &s.main, "src/c").await?;
    ws.run_checked(&["update-ref", "refs/pull/35/head", &head], None, None)
        .await?;
    fleet.publish(&for_35(facts, &s.head, &head)).await?;
    let mut ask = fleet.landing_of("land-35", 35, &head);
    ask.about.as_mut().unwrap().issue = Some(13);
    Ok(ask)
}

fn last_status(hub: &MemoryHub, pr: u64) -> Option<Message> {
    stated(hub, STATUS)
        .into_iter()
        .rfind(|m| m.body["pr"] == pr)
}

async fn finish_gate(fleet: &Fleet, request: &Message, result: Work) -> Result<()> {
    let [base, head, id] = ["base", "head", "id"].map(|key| request.body[key].as_str().unwrap());
    let tree = fleet.rig.primary.merge_tree(base, head).await?.unwrap();
    let builder = fleet.hub("builder");
    let tester = fleet.hub("tester");
    answer_gate(
        builder.as_ref(),
        tester.as_ref(),
        result,
        request,
        id,
        &tree,
    )
    .await
}

#[tokio::test]
async fn batch_zero_during_save_keeps_unsent_asks_in_queue_order_after_restart() -> Result<()> {
    let rig = change("", None, &["src/b"]).await?;
    let (fleet, hub) = set_up(rig, ONLY, Work::Pass).await?;
    let figures = |batch| format!("stack_ahead=3\ngates_ahead=1\nbatch={batch}");
    fleet.figures(&figures(1))?;
    let facts = fleet.facts().await?;
    let (late, initial): (Vec<_>, Vec<_>) = facts
        .iter()
        .cloned()
        .partition(|m| m.env.kind == "evt.forge.review");
    assert!(!late.is_empty());
    fleet.publish(&initial).await?;
    let second = second_ask(&fleet, &facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    fleet.ask("coordinator", second).await?;

    let judging = hub.gate("get:doc.forge.risk.demo.35");
    let pause = async {
        judging.reached().await;
        let still = hub.gate(&format!("wrote:{KEY}"));
        let save = hub.gate(&format!("wrote:{KEY}"));
        judging.open();
        still.reached().await;
        still.open();
        save.reached().await;
        let status = last_status(&hub, 35).unwrap();
        assert!(
            row(&status, 5).1.contains("no build yet"),
            "{}",
            status.body
        );
        fleet.figures(&figures(0))?;
        save.open();
        hub.until(|hub| {
            !stated(hub, GATE).is_empty()
                || last_status(hub, 35).is_some_and(|m| row(&m, 5).1 == PAUSED)
        })
        .await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = pause => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert!(stated(&hub, GATE).is_empty());
    let saved = fleet.hub("lander").doc_get(KEY).await?.unwrap().value;

    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));
    fleet.publish(&late).await?;
    fleet.figures(&figures(1))?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| {
        !stated(hub, GATE).is_empty() || !stated(hub, REFUSED).is_empty()
    })
    .await;
    let gates = stated(&hub, GATE);
    assert_eq!(
        gates[0].body["issue"], 34,
        "saved gates before restart: {}",
        saved["gates"]
    );
    assert!(
        saved["gates"].is_null(),
        "unsent gate saved: {}",
        saved["gates"]
    );
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn batch_zero_after_dispatch_allows_running_work_to_land() -> Result<()> {
    let rig = change("", None, &["src/b"]).await?;
    let (fleet, hub) = set_up(rig, ONLY, Work::Slow("repository")).await?;
    let facts = fleet.facts().await?;
    let (lander, running) = begin(&fleet).await?;
    let act = async {
        hub.until(|hub| last_status(hub, 34).is_some_and(|m| row(&m, 5).1.contains(" asked")))
            .await;
        let gates = stated(&hub, GATE);
        assert_eq!(gates.len(), 1);
        fleet.figures("batch=0")?;
        let second = second_ask(&fleet, &facts).await?;
        fleet.ask("coordinator", second).await?;
        hub.until(|hub| {
            stated(hub, GATE).len() > 1
                || last_status(hub, 35).is_some_and(|m| row(&m, 5).1 == PAUSED)
        })
        .await;
        assert_eq!(stated(&hub, GATE).len(), 1);
        let first = last_status(&hub, 34).unwrap();
        assert_eq!(first.body["queue"]["of"], 2);
        assert!(row(&first, 5).1.contains(" asked"), "{}", first.body);
        finish_gate(&fleet, &gates[0], Work::Pass).await?;
        hub.until(|hub| {
            let queue = hub.writes().into_iter().rfind(|w| w.name == QUEUE).unwrap();
            let remaining = queue.value["asks"].as_array().unwrap();
            (!stated(hub, LANDED).is_empty() && remaining.len() == 1)
                || !stated(hub, REFUSED).is_empty()
        })
        .await;
        assert_eq!(
            stated(&hub, LANDED)[0].env.about.as_ref().unwrap().pr,
            Some(34)
        );
        assert_eq!(fleet.asks().await?[0]["pr"], 35);
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn batch_zero_keeps_a_failure_visible_while_its_other_platform_waits() -> Result<()> {
    let rig = change("", None, &["src/b"]).await?;
    let units = "[github.gate.demo.units.repository]\nverdicts=['linux-x86_64', 'macos-arm64']\n";
    let (fleet, hub) = set_up(rig, units, Work::LateMacOnce).await?;
    let host = fleet.dir.path().join("host.toml");
    let text = std::fs::read_to_string(&host)?;
    std::fs::write(
        &host,
        format!("{text}[lander.gate]\nstop_on_failure=false\n"),
    )?;
    let (lander, running) = begin(&fleet).await?;
    let act = async {
        hub.until(|hub| {
            let gates = stated(hub, GATE);
            gates.len() == 2
                && gates.iter().all(|m| {
                    hub.replies()
                        .iter()
                        .any(|(_, reply)| reply.body["id"] == m.env.id)
                })
        })
        .await;
        let linux = stated(&hub, GATE)
            .into_iter()
            .find(|m| m.body["platform"] == "linux")
            .unwrap();
        fleet.figures("batch=0")?;
        finish_gate(&fleet, &linux, Work::BuildFails).await?;
        hub.until(|hub| {
            last_status(hub, 34).is_some_and(|m| {
                let (_, reason) = row(&m, 5);
                reason == PAUSED || reason.contains("build failed")
            })
        })
        .await;
        let status = last_status(&hub, 34).unwrap();
        let (gate, why) = row(&status, 5);
        assert_eq!(gate, "missing");
        assert!(
            why.contains("macos-arm64: no build yet") && why.contains("linux-x86_64: build failed"),
            "{why}"
        );
        assert!(stated(&hub, REFUSED).is_empty());

        fleet.clock.advance(seconds(RETRY));
        fleet
            .ask("coordinator", fleet.landing().id("retry-34"))
            .await?;
        hub.until(|hub| ended(hub) || landed(hub)).await;
        let refused = &stated(&hub, REFUSED)[0];
        assert_eq!(refused.body["failure"], "build_failed");
        assert_eq!(
            stated(&hub, GATE)
                .iter()
                .filter(|m| m.body["platform"] == "macos")
                .count(),
            2
        );
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_path_that_no_row_covers_ends_the_ask_without_a_gate() -> Result<()> {
    let some = format!("{DEMO}{ONLY}paths=['docs/']\n");
    for (files, said) in [
        (&["crates/gh/a"][..], "no gate covers crates/gh/a"),
        (&["docs/a", "units/demo/b"], "the change crosses units"),
    ] {
        let rig = change("demo", None, files).await?;
        let (fleet, hub, lander, running) = asked(rig, &some).await?;
        until(&lander, &hub, |hub| landed(hub) || ended(hub)).await;
        let refused = stated(&hub, REFUSED);
        let line = refused[0].body["line"].as_str().unwrap();
        assert!(line.contains(said), "{line}");
        assert!(fleet.gates.lock().unwrap().is_empty());
        assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
        running.stop().await?;
    }
    Ok(())
}

/// The ask waits, and lands once the owner has set the row.
#[tokio::test]
async fn settings_that_do_not_fit_the_repository_hold_the_ask_until_they_do() -> Result<()> {
    let unit = "units/demo/unit.toml";
    let old = "github.gate.demo.units has only the row repository, and units/demo/unit.toml exists";
    for (main, files, units, said) in [
        (Some(unit), &["units/demo/b"][..], ONLY, old),
        // The change brings the first unit.
        (None, &[unit], ONLY, old),
        (
            Some(unit),
            &["units/demo/b"],
            "",
            "set github.gate.demo.units.",
        ),
    ] {
        let rig = change("demo", main, files).await?;
        let (fleet, hub, lander, running) = asked(rig, units).await?;
        until(&lander, &hub, |hub| !stated(hub, STATUS).is_empty()).await;
        let status = stated(&hub, STATUS).pop().unwrap();
        let (state, why) = row(&status, 1);
        assert!(state == "fails" && why.contains(said), "{state}: {why}");
        assert!(stated(&hub, REFUSED).is_empty() && fleet.gates.lock().unwrap().is_empty());
        Fleet::rows(fleet.dir.path(), DEMO)?;
        until(&lander, &hub, |hub| landed(hub) || ended(hub)).await;
        assert_eq!(stated(&hub, LANDED)[0].body["units"][0]["unit"], "demo");
        running.stop().await?;
    }
    Ok(())
}

/// Each check of an attempt reads the settings again. Under other rows the
/// same paths can need another gate.
#[tokio::test]
async fn rows_that_changed_since_the_gate_was_chosen_stop_the_push() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let h = Arc::new(hub.connect("lander"));
    let r = Rig::new().await?;
    let (msg, _, peers) = dispatch_inputs(&r, &hub).await?;
    let rules = hub.connect("rules");
    rules
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let mut journal = Journal::acquire(h, "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let row = json!({"verdicts":["linux-x86_64"]});
    for (rows, lands) in [
        (json!({"demo":row,"repository":row}), false),
        (json!({"demo":row}), true),
    ] {
        let mut gate = peers.gate();
        gate.rows = Some(&rows);
        let (staged, mark) = (r.staged.clone(), r.mark.clone());
        let sent = journal
            .attempt(&r.remote, staged, mark, &gate, async || Ok(9))
            .await;
        let main = r.primary.resolve_commit(MAIN).await?;
        if lands {
            sent?;
            assert_eq!(main, r.staged.merge);
        } else {
            let e = sent.unwrap_err().to_string();
            assert!(e.contains("landing settings changed"), "{e}");
            assert_eq!(main, r.staged.main);
        }
    }
    Ok(())
}

const RELEASE: &str = "repo = \"demo\"\n[release]\npaths=['docs/releases']\nsteps=['full']\n\
                       [[step]]\nname='unit'\n[[step]]\nname='full'\n";

/// The lander compares the merge itself (hgl-ai#3594): the gate of a release
/// cut that left out a release step moves nothing.
#[tokio::test]
async fn a_release_cut_lands_only_with_its_release_steps() -> Result<()> {
    let (cut, other) = ("docs/releases/1.md", "docs/a.md");
    let left_out = Work::Planned(RELEASE, &[("unit", false), ("full", true)]);
    let whole = Work::Planned(RELEASE, &[("unit", false), ("full", false)]);
    for (path, work, lands) in [
        (cut, left_out, false),
        (cut, whole, true),
        (other, left_out, true),
    ] {
        let rig = change_with(RELEASE, "", None, &[path]).await?;
        let (fleet, hub, lander, running) = played(rig, ONLY, work).await?;
        let unproved = |hub: &MemoryHub| {
            let last = stated(hub, STATUS).pop();
            last.is_some_and(|m| row(&m, 5).1.contains("does not prove this gate"))
        };
        until(&lander, &hub, |hub| {
            landed(hub) || ended(hub) || unproved(hub)
        })
        .await;
        let main = fleet.on(MAIN).await?;
        assert_eq!(landed(&hub), lands, "{path}");
        if !lands {
            // The owner is told which rule refused the pass (#3551).
            let last = stated(&hub, STATUS).pop().unwrap();
            let (_, why) = row(&last, 5);
            assert!(why.contains("[release] steps did not pass"), "{why}");
        }
        assert_eq!(main != fleet.rig.staged.main, lands, "{path}");
        assert_eq!(fleet.gates.lock().unwrap().len(), 1);
        running.stop().await?;
    }
    Ok(())
}

/// Without its own comparison the lander counts no pass, so it asks for none.
#[tokio::test]
async fn a_change_that_cannot_be_compared_gets_no_gate() -> Result<()> {
    let bad = "repo = \"demo\"\n[release]\npaths=['docs/**']\nsteps=['full']\n";
    let rig = change_with(bad, "", None, &["src/b"]).await?;
    let mut staged = rig.staged.clone();
    let e = Change::read(&rig.remote.ws, &staged).await.unwrap_err();
    assert!(e.to_string().contains("[release]"), "{e}");
    let (fleet, hub, lander, running) = asked(rig, ONLY).await?;
    until(&lander, &hub, |hub| !stated(hub, STATUS).is_empty()).await;
    let status = stated(&hub, STATUS).pop().unwrap();
    let (_, why) = row(&status, 5);
    assert!(why.contains("[release] of tests.toml"), "{why}");
    assert!(fleet.gates.lock().unwrap().is_empty());
    assert_eq!(fleet.on(MAIN).await?, staged.main);
    running.stop().await?;

    let rig = change_with(RELEASE, "", None, &["src/b"]).await?;
    staged = rig.staged.clone();
    Change::read(&rig.remote.ws, &staged).await?;
    staged.main = "e".repeat(40);
    let e = Change::read(&rig.remote.ws, &staged).await.unwrap_err();
    assert!(e.to_string().contains("cannot be compared"), "{e}");
    Ok(())
}
