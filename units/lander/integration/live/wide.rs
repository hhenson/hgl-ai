//! Wide (`kit/` and `contracts/`) landing limits: allowed UTC hours and how many
//! run at once (hgl-ai#5659), from real Git against played peers.
use super::ahead::Run;
use super::matrix::{
    ask_read, contract_read_for, designers, install_checks, read, rig, rig_with, rows,
};
use super::repository::with_text;
use super::*;
use hgl_ai_kit::clock::parse_stamp;

fn stamp(s: &str) -> Time {
    parse_stamp(s).unwrap()
}

fn waived_rows() -> String {
    format!("tiers.2.review_receipt=false\n{}", rows(""))
}

fn told(hub: &MemoryHub, pr: u64) -> Vec<Message> {
    let mut all = stated(hub, STATUS);
    all.retain(|m| m.body["pr"] == pr);
    all
}

fn says_line5(hub: &MemoryHub, pr: u64, what: &str) -> bool {
    told(hub, pr)
        .iter()
        .any(|m| row(m, 5).0 == "missing" && row(m, 5).1.contains(what))
}

fn landings(hub: &MemoryHub) -> Vec<u64> {
    stated(hub, LANDED)
        .iter()
        .map(|m| m.env.about.as_ref().unwrap().pr.unwrap())
        .collect()
}

fn gates_of(hub: &MemoryHub, pr: u64) -> usize {
    let mut seen = std::collections::BTreeSet::new();
    stated(hub, GATE)
        .into_iter()
        .filter(|m| seen.insert(m.env.id.clone()))
        .filter(|m| m.body["issue"] == pr)
        .count()
}

fn kit_building(hub: &MemoryHub, pr: u64, main: &str) -> bool {
    told(hub, pr).iter().any(|m| {
        let (_, rec) = row(m, 5);
        m.body["main"] == json!(main)
            && rec.contains("kit linux-x86_64: build ")
            && rec.contains("kit macos-arm64: build ")
    })
}

async fn finish_unit(run: &Run, pr: u64, unit: &str) -> Result<()> {
    finish_matching(run, pr, unit, None).await
}

async fn finish_matching(run: &Run, pr: u64, unit: &str, platform: Option<&str>) -> Result<()> {
    let main = run.fleet.on(MAIN).await?;
    let mut seen = std::collections::BTreeSet::new();
    let matching: Vec<_> = stated(&run.hub, GATE)
        .into_iter()
        .filter(|m| seen.insert(m.env.id.clone()))
        .filter(|m| {
            m.body["issue"] == pr
                && m.body["unit"] == unit
                && m.body["base"] == json!(main)
                && platform.is_none_or(|p| m.body["platform"] == p)
        })
        .collect();
    assert!(!matching.is_empty(), "no gate for #{pr} {unit} on {main}");
    let (builder, tester) = (run.fleet.hub("builder"), run.fleet.hub("tester"));
    for m in &matching {
        let [id, base, head] = ["id", "base", "head"].map(|k| m.body[k].as_str().unwrap());
        let tree = run.fleet.rig.primary.merge_tree(base, head).await?.unwrap();
        answer_gate(builder.as_ref(), tester.as_ref(), Work::Pass, m, id, &tree).await?;
    }
    Ok(())
}

/// Set up a fleet at `at` with these files as PRs 34, 35, ... and `wide` settings.
/// `late_34`: omit this event kind when publishing PR 34's facts.
async fn start_wide(
    at: &str,
    work: Work,
    files: &[&str],
    wide: &str,
    late_34: &str,
) -> Result<(Run, Vec<Message>)> {
    let rig = rig(&[files[0]]).await?;
    let clock = ScriptedClock::new(stamp(at));
    let idle = Arc::new(Idle::default());
    let hub = memory(Watched(clock.clone(), seconds(RETRY), idle.clone()));
    let of = hub.clone();
    let connect: Connect = Box::new(move |who| Arc::new(of.connect(who)));
    let fleet = Fleet::of(connect, clock, work, rig, &waived_rows()).await?;
    install_checks(&fleet)?;
    fleet.wide(wide)?;
    let lease = 3 * RETRY;
    fleet.figures(&format!(
        "retry_seconds={RETRY}\nlease_seconds={lease}\ngates_ahead=6"
    ))?;

    let s = &fleet.rig.staged;
    let ws = &fleet.rig.primary;
    let own = fleet.hub("lander");
    let mut seen = own.doc_get(VISITS).await?.unwrap();
    for pr in 36..(34 + files.len() as u64) {
        let mut row = seen.value["seen"]["34"].clone();
        row["visit"] = json!(visit_of(&fleet.rig.visit, pr));
        seen.value["seen"][pr.to_string()] = row;
    }
    own.doc_update(VISITS, seen.value, seen.revision).await?;

    let facts = fleet.facts().await?;
    let told_34: Vec<_> = facts
        .iter()
        .filter(|m| m.env.kind != late_34)
        .cloned()
        .collect();
    fleet.publish(&told_34).await?;
    let mut asks = vec![fleet.landing()];
    for (n, file) in (1u64..).zip(&files[1..]) {
        let pr = 34 + n;
        let head = with_text(ws, &s.main, file, &format!("{pr}\n")).await?;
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
    let run = Run {
        fleet,
        hub,
        idle,
        lander,
        running,
    };
    Ok((run, facts))
}

#[tokio::test]
async fn outside_wide_hours_a_kit_ask_waits_without_a_gate_and_holds_up_nobody() -> Result<()> {
    let files = ["kit/src/lib.rs", "units/demo/src/a"];
    let wide = "at_once=1\nhours='01:00-07:00'";
    let (run, _) = start_wide("20261218T000000Z", Work::Pass, &files, wide, "").await?;
    let wait = "wait until 20261218T010000Z (wide.hours is 01:00-07:00 UTC)";
    run.until(|hub| landings(hub) == [35] && says_line5(hub, 34, wait))
        .await?;
    assert_eq!(landings(&run.hub), [35]);
    assert_eq!(gates_of(&run.hub, 34), 0);
    assert!(stated(&run.hub, REFUSED).is_empty());

    run.fleet.clock.set(stamp("20261218T010000Z"));
    run.until(|hub| landings(hub) == [35, 34]).await?;
    assert_eq!(gates_of(&run.hub, 34), 7);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn outside_wide_hours_a_contracts_ask_waits_and_holds_up_nobody() -> Result<()> {
    let files = ["contracts/b.json", "units/demo/src/a"];
    let wide = "at_once=1\nhours='01:00-07:00'";
    let (run, _) = start_wide("20261218T120000Z", Work::Pass, &files, wide, "").await?;
    designers(&run.fleet, &["designer"]).await?;
    let trigger = run.fleet.hub("lander").events_tail().await?.seq;
    ask_read(&run.fleet, trigger).await?;
    read(&run.fleet).await?;

    let wait = "wait until 20261219T010000Z (wide.hours is 01:00-07:00 UTC)";
    run.until(|hub| landings(hub) == [35] && says_line5(hub, 34, wait))
        .await?;
    assert_eq!(landings(&run.hub), [35]);
    assert_eq!(gates_of(&run.hub, 34), 0);
    assert!(stated(&run.hub, REFUSED).is_empty());

    run.fleet.clock.set(stamp("20261219T010000Z"));
    run.until(|hub| landings(hub) == [35, 34]).await?;
    assert_eq!(gates_of(&run.hub, 34), 2);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_wide_gate_that_has_begun_finishes_after_wide_hours_end() -> Result<()> {
    let files = ["kit/src/lib.rs"];
    let wide = "at_once=1\nhours='01:00-07:00'";
    let (run, _) = start_wide("20261218T065000Z", Work::Slow("kit"), &files, wide, "").await?;
    let main = run.fleet.rig.staged.main.clone();
    run.until(|hub| kit_building(hub, 34, &main)).await?;
    assert!(landings(&run.hub).is_empty());

    // Hours end and the lander restarts; the begun gate still finishes and lands.
    run.fleet.clock.set(stamp("20261218T073000Z"));
    let run = run.restarted().await?;
    let before = told(&run.hub, 34).len();
    let resumed = |hub: &MemoryHub| {
        told(hub, 34)[before..].iter().any(|m| {
            let (_, rec) = row(m, 5);
            m.body["main"] == json!(main)
                && rec.contains("kit linux-x86_64: build ")
                && rec.contains("kit macos-arm64: build ")
        })
    };
    run.until(resumed).await?;
    assert!(
        !told(&run.hub, 34)[before..]
            .iter()
            .any(|m| row(m, 5).1.contains("wait until")),
        "{:?}",
        &told(&run.hub, 34)[before..]
    );
    finish_unit(&run, 34, "kit").await?;
    run.until(|hub| landings(hub) == [34]).await?;
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn wide_at_once_limits_concurrent_wide_gates_and_second_waits() -> Result<()> {
    let files = ["kit/src/a.rs", "kit/src/b.rs"];
    let wide = "at_once=1\nhours='01:00-07:00'";
    let (run, _) = start_wide("20261218T020000Z", Work::Slow("kit"), &files, wide, "").await?;
    let main = run.fleet.rig.staged.main.clone();
    let wait = "wait for #34 to land (wide.at_once is 1)";
    run.until(|hub| kit_building(hub, 34, &main) && says_line5(hub, 35, wait))
        .await?;
    assert_eq!(gates_of(&run.hub, 34), 7);
    assert_eq!(gates_of(&run.hub, 35), 0);

    // Finish #34: #34 lands, then #35 starts its gate on the new main.
    finish_unit(&run, 34, "kit").await?;
    run.until(|hub| landings(hub) == [34]).await?;
    let next_main = run.fleet.on(MAIN).await?;
    run.until(|hub| kit_building(hub, 35, &next_main)).await?;
    finish_unit(&run, 35, "kit").await?;
    run.until(|hub| landings(hub) == [34, 35]).await?;
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_running_wide_gate_behind_a_late_wide_ask_blocks_it_at_once_one() -> Result<()> {
    let files = ["kit/src/a.rs", "kit/src/b.rs"];
    let wide = "at_once=1\nhours='01:00-07:00'";
    let late = "evt.forge.review";
    let at = "20261218T020000Z";
    let (run, facts) = start_wide(at, Work::Slow("kit"), &files, wide, late).await?;
    let main = run.fleet.rig.staged.main.clone();
    // #34 lacks review facts so #35 starts its wide gate first.
    run.until(|hub| kit_building(hub, 35, &main)).await?;
    assert_eq!(gates_of(&run.hub, 34), 0);

    // #34 now becomes ready, ahead in queue order, and must wait for #35.
    let missing: Vec<_> = facts.into_iter().filter(|m| m.env.kind == late).collect();
    run.fleet.publish(&missing).await?;
    let wait = "wait for #35 to land (wide.at_once is 1)";
    run.until(|hub| says_line5(hub, 34, wait)).await?;
    assert_eq!(gates_of(&run.hub, 34), 0);
    assert!(landings(&run.hub).is_empty());

    // Once #35 lands, #34 starts its gate and lands.
    finish_unit(&run, 35, "kit").await?;
    run.until(|hub| landings(hub) == [35]).await?;
    let next_main = run.fleet.on(MAIN).await?;
    run.until(|hub| kit_building(hub, 34, &next_main)).await?;
    finish_unit(&run, 34, "kit").await?;
    run.until(|hub| landings(hub) == [35, 34]).await?;
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn wide_settings_are_live_shown_in_health_and_bad_values_keep_last_good() -> Result<()> {
    let files = ["kit/src/lib.rs"];
    let wide = "at_once=1\nhours='01:00-07:00'";
    let (run, _) = start_wide("20261218T120000Z", Work::Pass, &files, wide, "").await?;
    let wait = "wait until 20261219T010000Z (wide.hours is 01:00-07:00 UTC)";
    run.until(|hub| says_line5(hub, 34, wait)).await?;
    assert_eq!(gates_of(&run.hub, 34), 0);

    let shown = health(&run.fleet).await?;
    assert!(
        shown.contains("wide.at_once 1, wide.hours 01:00-07:00"),
        "{shown}"
    );
    assert!(!shown.contains("last good in force"), "{shown}");

    // Bad hours keep the last good settings and warn in health check `settings`.
    run.fleet.wide("at_once=1\nhours='25:00-07:00'")?;
    let shown = health(&run.fleet).await?;
    assert!(shown.contains("last good in force"), "{shown}");
    assert!(
        shown.contains("wide.at_once 1, wide.hours 01:00-07:00"),
        "{shown}"
    );
    assert_eq!(gates_of(&run.hub, 34), 0);

    // Setting at_once = 0 pauses wide landings even inside open hours.
    run.fleet.wide("at_once=0\nhours='00:00-24:00'")?;
    let shown = health(&run.fleet).await?;
    assert!(!shown.contains("last good in force"), "{shown}");
    assert!(
        shown.contains("wide.at_once 0, wide.hours 00:00-24:00"),
        "{shown}"
    );
    run.until(|hub| says_line5(hub, 34, "wide.at_once is 0"))
        .await?;
    assert_eq!(gates_of(&run.hub, 34), 0);

    // Opening the window live lets the waiting ask start its gate and land.
    run.fleet.wide("at_once=1\nhours='11:00-13:00'")?;
    let shown = health(&run.fleet).await?;
    assert!(
        shown.contains("wide.at_once 1, wide.hours 11:00-13:00"),
        "{shown}"
    );
    run.until(|hub| landings(hub) == [34]).await?;
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn midnight_wrapping_wide_hours_hold_outside_and_allow_past_midnight() -> Result<()> {
    let files = ["kit/src/lib.rs"];
    let wide = "at_once=1\nhours='21:00-03:00'";
    let (run, _) = start_wide("20261218T203000Z", Work::Pass, &files, wide, "").await?;
    let wait = "wait until 20261218T210000Z (wide.hours is 21:00-03:00 UTC)";
    run.until(|hub| says_line5(hub, 34, wait)).await?;
    assert_eq!(gates_of(&run.hub, 34), 0);

    run.fleet.clock.set(stamp("20261219T013000Z"));
    run.until(|hub| landings(hub) == [34]).await?;
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

/// #34 is judged inside wide hours; before the batch is saved and sent, either the clock
/// crosses the end of wide hours or `wide.at_once` is lowered to 0 live. Neither sends a
/// fresh gate for #34, while #35 (a normal unit) still lands.
#[tokio::test]
async fn fresh_wide_gate_is_rechecked_before_dispatch() -> Result<()> {
    for pause in [false, true] {
        let files = ["kit/src/lib.rs", "units/demo/src/a"];
        let wide = "at_once=1\nhours='01:00-07:00'";
        let (run, _) = start_wide("20261218T065955Z", Work::Pass, &files, wide, "").await?;
        let held = run.hub.gate("get:doc.forge.risk.demo.35");
        let shift = async {
            held.reached().await;
            if pause {
                run.fleet.wide("at_once=0\nhours='01:00-07:00'")?;
            } else {
                run.fleet.clock.set(stamp("20261218T070000Z"));
            }
            held.open();
            std::future::pending::<Result<()>>().await
        };
        let wait = if pause {
            "wide.at_once is 0"
        } else {
            "wait until 20261219T010000Z (wide.hours is 01:00-07:00 UTC)"
        };
        tokio::select! {
            biased;
            ended = shift => ended?,
            ended = run.until(|hub| landings(hub) == [35] && says_line5(hub, 34, wait)) => ended?,
        }
        assert_eq!(gates_of(&run.hub, 34), 0, "pause={pause}");
        assert_eq!(landings(&run.hub), [35], "pause={pause}");
        assert!(stated(&run.hub, REFUSED).is_empty(), "pause={pause}");
        run.running.stop().await?;
    }
    Ok(())
}

/// #35 has `kit linux-x86_64` building while `kit macos-arm64` replies late, which puts #35
/// in `untaken`. When #34 becomes ready ahead of it, #34 must still wait for #35, and once
/// wide hours end, #35's already-begun gate keeps retrying its untaken platform.
#[tokio::test]
async fn partial_untaken_running_wide_gate_blocks_late_ask_and_retries_past_hours() -> Result<()> {
    let files = ["kit/src/a.rs", "kit/src/b.rs"];
    let wide = "at_once=1\nhours='01:00-07:00'";
    let late = "evt.forge.review";
    let at = "20261218T065000Z";
    let work = Work::LateAndLost("kit");
    let (run, facts) = start_wide(at, work, &files, wide, late).await?;
    let main = run.fleet.rig.staged.main.clone();
    let partial = |hub: &MemoryHub| {
        told(hub, 35).iter().any(|m| {
            let (_, rec) = row(m, 5);
            m.body["main"] == json!(main)
                && rec.contains("kit linux-x86_64: build ")
                && rec.contains("kit macos-arm64: no build yet")
        })
    };
    run.until(partial).await?;
    assert_eq!(gates_of(&run.hub, 34), 0);

    // #34 becomes ready ahead in queue order and must wait for #35 despite #35's late macOS.
    let missing: Vec<_> = facts.into_iter().filter(|m| m.env.kind == late).collect();
    run.fleet.publish(&missing).await?;
    let wait = "wait for #35 to land (wide.at_once is 1)";
    run.until(|hub| says_line5(hub, 34, wait)).await?;
    assert_eq!(gates_of(&run.hub, 34), 0);

    // Once wide hours end, #35 (already begun) still retries macOS while #34 waits for tomorrow.
    let before_35 = gates_of(&run.hub, 35);
    run.fleet.clock.set(stamp("20261218T073000Z"));
    let until_next = "wait until 20261219T010000Z (wide.hours is 01:00-07:00 UTC)";
    run.until(|hub| gates_of(hub, 35) > before_35 && says_line5(hub, 34, until_next))
        .await?;
    assert_eq!(gates_of(&run.hub, 34), 0);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

/// With `stack_ahead > 0`, #34 lacks review while #35 is ready; the wide window closes
/// during `save_gates` for #35 and the lander stops right there before any request leaves.
/// Because fresh wide asks are not saved to `gates` until a builder accepts them, supplying
/// #34's review and restarting at reopening preserves queue order (#34 lands before #35).
#[tokio::test]
async fn crash_during_save_before_dispatch_preserves_queue_order_with_stack_ahead() -> Result<()> {
    let files = ["kit/src/a.rs", "kit/src/b.rs"];
    let wide = "at_once=1\nhours='01:00-07:00'";
    let late = "evt.forge.review";
    let at = "20261218T065955Z";
    let (run, facts) = start_wide(at, Work::Pass, &files, wide, late).await?;
    let lease = 3 * RETRY;
    run.fleet.figures(&format!(
        "retry_seconds={RETRY}\nlease_seconds={lease}\ngates_ahead=6\nstack_ahead=3"
    ))?;

    let point = format!("wrote:{KEY}");
    let stop_in_save = async {
        loop {
            let wrote = run.hub.gate(&point);
            wrote.reached().await;
            if !told(&run.hub, 35).is_empty() {
                run.fleet.clock.set(stamp("20261218T070000Z"));
                wrote.open();
                return Ok::<_, anyhow::Error>(());
            }
            wrote.open();
        }
    };
    tokio::select! {
        biased;
        ended = stop_in_save => ended?,
        ended = run.until(|hub| !landings(hub).is_empty()) => ended?,
    }
    assert_eq!(gates_of(&run.hub, 35), 0);
    assert_eq!(gates_of(&run.hub, 34), 0);
    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    assert!(saved["gates"].is_null(), "{saved}");

    let missing: Vec<_> = facts.into_iter().filter(|m| m.env.kind == late).collect();
    run.fleet.publish(&missing).await?;
    run.fleet.clock.set(stamp("20261219T010000Z"));
    let run = run.restarted().await?;
    run.until(|hub| landings(hub).len() == 2).await?;
    assert_eq!(landings(&run.hub), [34, 35]);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

/// A normal unit (#34) and two fresh wide asks (#35, #36) are batched at `at_once=2`;
/// right after `save_gates` writes #34's gate row, `wide.at_once` drops to 1 or 0. The
/// final synchronous check drops excess fresh wide asks with no further journal write and
/// dispatches only what the live limit allows.
#[tokio::test]
async fn fresh_wide_batch_trimmed_synchronously_after_save_gates() -> Result<()> {
    for target in [1u32, 0] {
        let files = ["units/demo/src/a", "kit/src/a.rs", "kit/src/b.rs"];
        let wide = "at_once=2\nhours='01:00-07:00'";
        let at = "20261218T020000Z";
        let work = match target {
            1 => Work::Slow("kit"),
            _ => Work::Pass,
        };
        let (run, _) = start_wide(at, work, &files, wide, "").await?;
        let old_main = run.fleet.rig.staged.main.clone();
        let point = format!("wrote:{KEY}");
        let lower_on_save = async {
            loop {
                let wrote = run.hub.gate(&point);
                wrote.reached().await;
                let saved_demo = run
                    .hub
                    .writes()
                    .into_iter()
                    .rfind(|w| w.name == KEY)
                    .is_some_and(|w| w.value["gates"].is_array());
                if saved_demo {
                    run.fleet
                        .wide(&format!("at_once={target}\nhours='01:00-07:00'"))?;
                    wrote.open();
                    break;
                }
                wrote.open();
            }
            std::future::pending::<Result<()>>().await
        };
        if target == 1 {
            let wait = "wait for #35 to land (wide.at_once is 1)";
            tokio::select! {
                biased;
                ended = lower_on_save => ended?,
                ended = run.until(|hub| landings(hub) == [34] && says_line5(hub, 36, wait)) => ended?,
            }
            let mut seen = std::collections::BTreeSet::new();
            let on_old = stated(&run.hub, GATE)
                .into_iter()
                .filter(|m| seen.insert(m.env.id.clone()))
                .filter(|m| m.body["issue"] == 35 && m.body["base"] == json!(old_main))
                .count();
            assert_eq!(on_old, 7);
            assert_eq!(gates_of(&run.hub, 36), 0);
        } else {
            let wait = "wide.at_once is 0";
            tokio::select! {
                biased;
                ended = lower_on_save => ended?,
                ended = run.until(|hub| {
                    landings(hub) == [34]
                        && says_line5(hub, 35, wait)
                        && says_line5(hub, 36, wait)
                }) => ended?,
            }
            assert_eq!(gates_of(&run.hub, 35), 0);
            assert_eq!(gates_of(&run.hub, 36), 0);
            assert_eq!(landings(&run.hub), [34]);
        }
        assert!(stated(&run.hub, REFUSED).is_empty(), "target={target}");
        run.running.stop().await?;
    }
    Ok(())
}

/// #35 passes `kit linux-x86_64` (and all other targets) while `kit macos-arm64` stays in
/// retry backoff (`running == false`, `untaken == true`, `open` empty). Its passed proofs
/// still count as begun and reserve the wide slot so a newly ready #34 waits for #35 even
/// across retry cycles.
#[tokio::test]
async fn passed_proof_in_retry_backoff_still_reserves_wide_slot() -> Result<()> {
    let files = ["kit/src/a.rs", "kit/src/b.rs"];
    let wide = "at_once=1\nhours='01:00-07:00'";
    let late = "evt.forge.review";
    let at = "20261218T020000Z";
    let work = Work::LateAndLost("kit");
    let (run, facts) = start_wide(at, work, &files, wide, late).await?;
    let main = run.fleet.rig.staged.main.clone();
    let building_linux = |hub: &MemoryHub| {
        told(hub, 35).iter().any(|m| {
            let (_, rec) = row(m, 5);
            m.body["main"] == json!(main)
                && rec.contains("kit linux-x86_64: build ")
                && rec.contains("kit macos-arm64: no build yet")
        })
    };
    run.until(building_linux).await?;

    // Finish only `kit linux`: now 6 of 7 proofs passed, nothing is running, and macOS is
    // in retry backoff (`State::Held`).
    finish_matching(&run, 35, "kit", Some("linux")).await?;
    let backoff = "1 of 7 proofs missing: kit macos-arm64: no build yet";
    run.until(|hub| says_line5(hub, 35, backoff)).await?;
    assert_eq!(gates_of(&run.hub, 34), 0);

    // #34 becomes ready while #35 has no running builds and macOS is in backoff.
    let missing: Vec<_> = facts.into_iter().filter(|m| m.env.kind == late).collect();
    run.fleet.publish(&missing).await?;
    let wait = "wait for #35 to land (wide.at_once is 1)";
    run.until(|hub| says_line5(hub, 34, wait)).await?;
    assert_eq!(gates_of(&run.hub, 34), 0);

    // Even after #35 retries macOS, #34 still has no gate.
    let before_35 = gates_of(&run.hub, 35);
    run.until(|hub| gates_of(hub, 35) > before_35).await?;
    assert_eq!(gates_of(&run.hub, 34), 0);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

/// With `stack_ahead > 0`, a fresh `kit` ask (#34) and a `release` ask (#35, no packed
/// inputs) leave in one batch. Recording #34 after builder acceptance preserves batch order
/// ahead of #35 so #35 does not land first and void #34's running gate.
#[tokio::test]
async fn mixed_fresh_wide_and_release_batch_preserves_order_with_stack_ahead() -> Result<()> {
    let release_files = [
        (
            "units/release/unit.toml",
            "name='release'\nplatforms=['linux-x86_64']\n",
        ),
        ("units/release/recipe.toml", TESTS),
        ("units/release/tests.toml", TESTS),
        ("units/release/release.toml", "[[release]]\nrepo='demo'\n"),
    ];
    let rig = rig_with(&release_files, &[("kit/src/lib.rs", "2\n")]).await?;
    let clock = ScriptedClock::new(stamp("20261218T020000Z"));
    let idle = Arc::new(Idle::default());
    let hub = memory(Watched(clock.clone(), seconds(RETRY), idle.clone()));
    let of = hub.clone();
    let connect: Connect = Box::new(move |who| Arc::new(of.connect(who)));
    let units = format!(
        "{}[github.gate.demo.units.release]\nverdicts=['linux-x86_64']\n",
        waived_rows()
    );
    let fleet = Fleet::of(connect, clock, Work::Slow("kit"), rig, &units).await?;
    install_checks(&fleet)?;
    fleet.wide("at_once=1\nhours='01:00-07:00'")?;
    let lease = 3 * RETRY;
    fleet.figures(&format!(
        "retry_seconds={RETRY}\nlease_seconds={lease}\ngates_ahead=6\nstack_ahead=3"
    ))?;

    let s = &fleet.rig.staged;
    let ws = &fleet.rig.primary;
    let facts = fleet.facts().await?;
    fleet.publish(&facts).await?;
    let head_35 = with_text(ws, &s.main, "units/release/src/a", "35\n").await?;
    ws.run_checked(&["update-ref", "refs/pull/35/head", &head_35], None, None)
        .await?;
    fleet
        .publish(&for_other(&facts, &s.head, &head_35, 1))
        .await?;
    let mut ask_35 = fleet.landing_of("land-35", 35, &head_35);
    ask_35.about.as_mut().unwrap().issue = Some(13);

    let (lander, running) = fleet.start(fleet.site()).await?;
    for ask in [fleet.landing(), ask_35] {
        let reply = fleet.ask("coordinator", ask).await?;
        assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    }
    let run = Run {
        fleet,
        hub,
        idle,
        lander,
        running,
    };

    let main = run.fleet.rig.staged.main.clone();
    let held_35 = |hub: &MemoryHub| {
        told(hub, 35)
            .iter()
            .any(|m| row(m, 1).1.contains("#34 is ahead") && row(m, 5).0 == "holds")
    };
    run.until(|hub| kit_building(hub, 34, &main) && held_35(hub))
        .await?;
    assert!(landings(&run.hub).is_empty());
    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    let saved_gates = saved["gates"].as_array().unwrap();
    let pos_34 = saved_gates
        .iter()
        .position(|row| row["request"] == "land-34")
        .unwrap();
    let pos_35 = saved_gates
        .iter()
        .position(|row| row["request"] == "land-35")
        .unwrap();
    assert!(pos_34 < pos_35, "{saved_gates:?}");

    finish_unit(&run, 34, "kit").await?;
    run.until(|hub| landings(hub).len() == 2).await?;
    assert_eq!(landings(&run.hub), [34, 35]);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

/// With `stack_ahead > 0`, #34 (ordinary unit) lacks review while #35 (`kit`) is accepted by
/// the builder. Either `record_started_wide` fails on the hub (`crash = false`) or the lander
/// stops before it writes (`crash = true`). Once #34 becomes ready, pending retry or restart
/// reconciliation preserves #35's priority so #34 does not land ahead of #35.
#[tokio::test]
async fn failed_record_or_crash_after_accept_keeps_wide_priority_with_stack_ahead() -> Result<()> {
    for crash in [false, true] {
        let files = ["units/demo/src/a", "kit/src/b.rs"];
        let wide = "at_once=1\nhours='01:00-07:00'";
        let late = "evt.forge.review";
        let at = "20261218T020000Z";
        let (run, facts) = start_wide(at, Work::Slow("kit"), &files, wide, late).await?;
        let lease = 3 * RETRY;
        run.fleet.figures(&format!(
            "retry_seconds={RETRY}\nlease_seconds={lease}\ngates_ahead=6\nstack_ahead=3"
        ))?;

        let main = run.fleet.rig.staged.main.clone();
        let missing: Vec<_> = facts.into_iter().filter(|m| m.env.kind == late).collect();
        let waiting_34 = |hub: &MemoryHub| {
            told(hub, 34).iter().any(|m| {
                row(m, 5).1.contains("passed on top of #35") || row(m, 1).1.contains("#35 is ahead")
            })
        };
        let point = format!("put:{KEY}");
        let run = if crash {
            let intercept = async {
                loop {
                    let put = run.hub.gate(&point);
                    put.reached().await;
                    let accepted = run
                        .hub
                        .writes()
                        .iter()
                        .any(|w| w.name.starts_with("doc.builder.build."));
                    if accepted {
                        return Ok::<_, anyhow::Error>(());
                    }
                    put.open();
                }
            };
            tokio::select! {
                biased;
                ended = intercept => ended?,
                ended = run.until(|hub| !landings(hub).is_empty()) => ended?,
            }
            let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
            assert!(saved["gates"].is_null(), "crash=true: {saved}");
            run.fleet.publish(&missing).await?;
            let run = run.restarted().await?;
            run.until(|hub| kit_building(hub, 35, &main) && waiting_34(hub))
                .await?;
            run
        } else {
            let intercept = async {
                loop {
                    let put = run.hub.gate(&point);
                    put.reached().await;
                    let accepted = run
                        .hub
                        .writes()
                        .iter()
                        .any(|w| w.name.starts_with("doc.builder.build."));
                    if accepted {
                        let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
                        assert!(saved["gates"].is_null(), "before cut: {saved}");
                        run.hub.cut(KEY, 0);
                        run.fleet.publish(&missing).await?;
                        put.open();
                        let retry = run.hub.gate(&point);
                        retry.reached().await;
                        let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
                        assert!(saved["gates"].is_null(), "at pending retry: {saved}");
                        retry.open();
                        break;
                    }
                    put.open();
                }
                std::future::pending::<Result<()>>().await
            };
            tokio::select! {
                biased;
                ended = intercept => ended?,
                ended = run.until(|hub| kit_building(hub, 35, &main) && waiting_34(hub)) => ended?,
            }
            run
        };
        assert!(landings(&run.hub).is_empty(), "crash={crash}");

        finish_unit(&run, 35, "kit").await?;
        run.until(|hub| landings(hub).len() == 2).await?;
        assert_eq!(landings(&run.hub), [35, 34], "crash={crash}");
        assert!(stated(&run.hub, REFUSED).is_empty(), "crash={crash}");
        run.running.stop().await?;
    }
    Ok(())
}

/// With `stack_ahead > 0` and `wide.at_once = 2`, #35 starts a kit gate while #34 lacks
/// review and #35's gate rows are saved. Once #34 gets review, #34 starts a second kit gate
/// and the lander stops after builder acceptance and before recording #34. On restart, #34
/// is appended after #35's older saved rows so #35 still lands first and is not voided.
#[tokio::test]
async fn crash_after_second_wide_accept_keeps_older_saved_wide_first() -> Result<()> {
    let files = ["kit/src/a.rs", "kit/src/b.rs"];
    let wide = "at_once=2\nhours='01:00-07:00'";
    let late = "evt.forge.review";
    let at = "20261218T020000Z";
    let (run, facts) = start_wide(at, Work::Slow("kit"), &files, wide, late).await?;
    let lease = 3 * RETRY;
    run.fleet.figures(&format!(
        "retry_seconds={RETRY}\nlease_seconds={lease}\ngates_ahead=6\nstack_ahead=3"
    ))?;

    let build_docs = |hub: &MemoryHub| {
        hub.writes()
            .into_iter()
            .filter(|w| w.name.starts_with("doc.builder.build."))
            .map(|w| w.name)
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    };
    let main = run.fleet.rig.staged.main.clone();
    run.until(|hub| kit_building(hub, 35, &main)).await?;
    let before_builds = build_docs(&run.hub);
    assert_eq!(before_builds, 7);

    let missing: Vec<_> = facts.into_iter().filter(|m| m.env.kind == late).collect();
    run.fleet.publish(&missing).await?;
    let point = format!("put:{KEY}");
    let stop_before_save_34 = async {
        loop {
            let put = run.hub.gate(&point);
            put.reached().await;
            if build_docs(&run.hub) > before_builds {
                return Ok::<_, anyhow::Error>(());
            }
            put.open();
        }
    };
    tokio::select! {
        biased;
        ended = stop_before_save_34 => ended?,
        ended = run.until(|hub| !landings(hub).is_empty()) => ended?,
    }
    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    let saved_gates = saved["gates"].as_array().unwrap();
    assert!(saved_gates.iter().any(|row| row["request"] == "land-35"));
    assert!(!saved_gates.iter().any(|row| row["request"] == "land-34"));

    let run = run.restarted().await?;
    run.until(|hub| kit_building(hub, 34, &main)).await?;
    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    let saved_gates = saved["gates"].as_array().unwrap();
    let pos_35 = saved_gates
        .iter()
        .position(|row| row["request"] == "land-35")
        .unwrap();
    let pos_34 = saved_gates
        .iter()
        .position(|row| row["request"] == "land-34")
        .unwrap();
    assert!(pos_35 < pos_34, "{saved_gates:?}");

    // Even if #34's kit gate finishes first, #35 is ahead so #34 waits and does not void #35.
    finish_unit(&run, 34, "kit").await?;
    let held_34 = |hub: &MemoryHub| {
        told(hub, 34)
            .iter()
            .any(|m| row(m, 1).1.contains("#35 is ahead") && row(m, 5).0 == "holds")
    };
    run.until(held_34).await?;
    assert!(landings(&run.hub).is_empty());

    finish_unit(&run, 35, "kit").await?;
    run.until(|hub| landings(hub) == [35]).await?;
    let main2 = run.fleet.on(MAIN).await?;
    run.until(|hub| kit_building(hub, 34, &main2)).await?;
    finish_unit(&run, 34, "kit").await?;
    run.until(|hub| landings(hub).len() == 2).await?;
    assert_eq!(landings(&run.hub), [35, 34]);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

/// With `stack_ahead > 0`, a failed `kit` build ends #35's first ask (`land-35`). Re-asking
/// #35 at the same head and main under a new request ID (`land-35-again`) behind a newly
/// ready ordinary ask (#34) must not recover #35's old failure as a live gate or promote #35
/// ahead of #34.
#[tokio::test]
async fn reasked_wide_after_failed_build_does_not_jump_ahead_with_stack_ahead() -> Result<()> {
    let files = ["units/demo/src/a", "kit/src/b.rs"];
    let wide = "at_once=1\nhours='01:00-07:00'";
    let late = "evt.forge.review";
    let at = "20261218T020000Z";
    let (run, facts) = start_wide(at, Work::Slow("kit"), &files, wide, late).await?;
    let lease = 3 * RETRY;
    run.fleet.figures(&format!(
        "retry_seconds={RETRY}\nlease_seconds={lease}\ngates_ahead=6\nstack_ahead=3"
    ))?;

    let main = run.fleet.rig.staged.main.clone();
    run.until(|hub| kit_building(hub, 35, &main)).await?;

    // Fail #35's `kit` build so `land-35` is refused and leaves the queue.
    let mut seen = std::collections::BTreeSet::new();
    let kit_reqs: Vec<_> = stated(&run.hub, GATE)
        .into_iter()
        .filter(|m| seen.insert(m.env.id.clone()))
        .filter(|m| {
            m.body["issue"] == 35 && m.body["unit"] == "kit" && m.body["base"] == json!(main)
        })
        .collect();
    assert!(!kit_reqs.is_empty());
    let (builder, tester) = (run.fleet.hub("builder"), run.fleet.hub("tester"));
    let (b, t) = (builder.as_ref(), tester.as_ref());
    for m in &kit_reqs {
        let [id, base, head] = ["id", "base", "head"].map(|k| m.body[k].as_str().unwrap());
        let tree = run.fleet.rig.primary.merge_tree(base, head).await?.unwrap();
        answer_gate(b, t, Work::BuildFails, m, id, &tree).await?;
    }
    run.until(|hub| {
        stated(hub, REFUSED).len() == 1
            && hub
                .writes()
                .into_iter()
                .rfind(|w| w.name == KEY)
                .is_some_and(|w| w.value["asks"].as_array().is_some_and(|a| a.len() == 1))
    })
    .await?;

    // Supply #34's review and re-ask #35 at the same head and main under a new request ID.
    let missing: Vec<_> = facts.into_iter().filter(|m| m.env.kind == late).collect();
    run.fleet.publish(&missing).await?;
    let head_35 = run.fleet.on("refs/pull/35/head").await?;
    let mut ask_35 = run.fleet.landing_of("land-35-again", 35, &head_35);
    ask_35.about.as_mut().unwrap().issue = Some(13);
    let reply = run.fleet.ask("coordinator", ask_35).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");

    // #34 must land first (while #35's new kit build stays slow).
    run.until(|hub| landings(hub) == [34]).await?;
    let main2 = run.fleet.on(MAIN).await?;
    run.until(|hub| kit_building(hub, 35, &main2)).await?;
    finish_unit(&run, 35, "kit").await?;
    run.until(|hub| landings(hub).len() == 2).await?;
    assert_eq!(landings(&run.hub), [34, 35]);
    assert_eq!(stated(&run.hub, REFUSED).len(), 1);
    run.running.stop().await?;
    Ok(())
}

async fn contracts_and_release(
    at: &str,
    work: Work,
    figures: &str,
) -> Result<(Fleet, MemoryHub, Arc<Idle>, Draft)> {
    let release_files = [
        (
            "units/release/unit.toml",
            "name='release'\nplatforms=['linux-x86_64']\n",
        ),
        ("units/release/recipe.toml", TESTS),
        ("units/release/tests.toml", TESTS),
        ("units/release/release.toml", "[[release]]\nrepo='demo'\n"),
    ];
    let rig = rig_with(&release_files, &[("contracts/a.json", "2\n")]).await?;
    let clock = ScriptedClock::new(stamp(at));
    let idle = Arc::new(Idle::default());
    let hub = memory(Watched(clock.clone(), seconds(RETRY), idle.clone()));
    let of = hub.clone();
    let connect: Connect = Box::new(move |who| Arc::new(of.connect(who)));
    let units = format!(
        "{}[github.gate.demo.units.release]\nverdicts=['linux-x86_64']\n",
        waived_rows()
    );
    let fleet = Fleet::of(connect, clock, work, rig, &units).await?;
    install_checks(&fleet)?;
    fleet.wide("at_once=1\nhours='01:00-07:00'")?;
    fleet.figures(figures)?;

    let s = &fleet.rig.staged;
    let ws = &fleet.rig.primary;
    let facts = fleet.facts().await?;
    fleet.publish(&facts).await?;
    let head_35 = with_text(ws, &s.main, "units/release/src/a", "35\n").await?;
    ws.run_checked(&["update-ref", "refs/pull/35/head", &head_35], None, None)
        .await?;
    fleet
        .publish(&for_other(&facts, &s.head, &head_35, 1))
        .await?;
    let mut ask_35 = fleet.landing_of("land-35", 35, &head_35);
    ask_35.about.as_mut().unwrap().issue = Some(13);

    Ok((fleet, hub, idle, ask_35))
}

/// [contracts_and_release] with both asked for, #34 in this life of its task, and #34 read.
async fn asked_pair(at: &str, work: Work, life: Option<u64>) -> Result<Run> {
    let lease = 3 * RETRY;
    let figures = format!(
        "retry_seconds={RETRY}\nask_seconds={RETRY}\nlease_seconds={lease}\n\
         gates_ahead=6\nstack_ahead=3"
    );
    let (fleet, hub, idle, ask_35) = contracts_and_release(at, work, &figures).await?;
    let mut ask_34 = fleet.landing();
    if let Some(life) = life {
        ask_34.body["life"] = json!(life);
    }
    let (lander, running) = fleet.start(fleet.site()).await?;
    for ask in [ask_34, ask_35] {
        let reply = fleet.ask("coordinator", ask).await?;
        assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    }
    let run = Run {
        fleet,
        hub,
        idle,
        lander,
        running,
    };
    designers(&run.fleet, &["designer"]).await?;
    let trigger = run.fleet.hub("lander").events_tail().await?.seq;
    ask_read(&run.fleet, trigger).await?;
    read(&run.fleet).await?;
    Ok(run)
}

/// With `stack_ahead > 0`, a fresh `contracts` gate (#34) has both builds recorded while
/// both replies are lost, followed in the same round by a `release` ask (#35, no packed
/// inputs). `ask_gates` accounts for #34's recorded builds before advancing to #35's
/// segment, keeping #34 out of `untaken` and ahead of #35 both live and across restart.
#[tokio::test]
async fn lost_replies_for_recorded_contracts_gate_keep_order_ahead_of_release() -> Result<()> {
    let lease = 3 * RETRY;
    let (fleet, hub, idle, ask_35) = contracts_and_release(
        "20261218T020000Z",
        Work::Lost("contracts", false),
        &format!("retry_seconds={RETRY}\nlease_seconds={lease}\ngates_ahead=6\nstack_ahead=3"),
    )
    .await?;

    let (lander, running) = fleet.start(fleet.site()).await?;
    for ask in [fleet.landing(), ask_35] {
        let reply = fleet.ask("coordinator", ask).await?;
        assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    }
    let run = Run {
        fleet,
        hub,
        idle,
        lander,
        running,
    };
    designers(&run.fleet, &["designer"]).await?;
    let trigger = run.fleet.hub("lander").events_tail().await?.seq;
    ask_read(&run.fleet, trigger).await?;
    read(&run.fleet).await?;

    let held_35 = |hub: &MemoryHub| {
        told(hub, 35)
            .iter()
            .any(|m| row(m, 1).1.contains("#34 is ahead") && row(m, 5).0 == "holds")
    };
    run.until(held_35).await?;
    assert!(landings(&run.hub).is_empty());
    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    let saved_gates = saved["gates"].as_array().unwrap();
    let pos_34 = saved_gates
        .iter()
        .position(|row| row["request"] == "land-34")
        .unwrap();
    let pos_35 = saved_gates
        .iter()
        .position(|row| row["request"] == "land-35")
        .unwrap();
    assert!(pos_34 < pos_35, "{saved_gates:?}");

    // Restart still keeps #34 ahead of #35 until #34's contracts builds finish.
    let run = run.restarted().await?;
    let before = told(&run.hub, 35).len();
    let looked_35 = run.hub.gate("get:doc.lander.judgement.demo.35");
    let after_restart = async {
        for _ in 0..WAITS {
            tokio::select! {
                biased;
                () = looked_35.reached() => {
                    looked_35.open();
                    // Let the round finish so any mistaken landing of #35 happens here.
                    tokio::select! {
                        biased;
                        () = run.hub.until(|hub| !landings(hub).is_empty()) => {}
                        () = run.idle.notified() => {}
                    }
                    return Ok::<_, anyhow::Error>(());
                }
                () = run.idle.notified() => run.fleet.clock.advance(seconds(RETRY)),
            }
        }
        anyhow::bail!("restarted lander did not look at #35")
    };
    tokio::select! {
        biased;
        done = after_restart => done?,
        ended = run.lander.work() => panic!("{ended:?}"),
    }
    assert!(landings(&run.hub).is_empty());
    assert_eq!(told(&run.hub, 35).len(), before);

    finish_unit(&run, 34, "contracts").await?;
    run.until(|hub| landings(hub).len() == 2).await?;
    assert_eq!(landings(&run.hub), [34, 35]);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

/// With `stack_ahead > 0`, both platforms of #35's `contracts` gate receive late replies
/// on their initial IDs, then accept their retries and publish passing build events before
/// the lander stops prior to saving `gates`. On restart, `plan::started_on` follows the
/// retry chain to recover #35's priority so a newly ready #34 waits behind #35.
#[tokio::test]
async fn crash_after_retried_contracts_gate_preserves_priority_with_stack_ahead() -> Result<()> {
    let files = ["units/demo/src/a", "contracts/a.json"];
    let wide = "at_once=1\nhours='01:00-07:00'";
    let late = "evt.forge.review";
    let at = "20261218T020000Z";
    let work = Work::LateThenBuilt("contracts");
    let (run, facts) = start_wide(at, work, &files, wide, late).await?;
    let lease = 3 * RETRY;
    run.fleet.figures(&format!(
        "retry_seconds={RETRY}\nlease_seconds={lease}\ngates_ahead=6\nstack_ahead=3"
    ))?;
    designers(&run.fleet, &["designer"]).await?;
    let trigger = run.fleet.hub("lander").events_tail().await?.seq;
    let head_35 = run.fleet.on("refs/pull/35/head").await?;
    contract_read_for(&run.fleet, trigger, 35, 13, &head_35).await?;

    let point = format!("put:{KEY}");
    let stop_before_save = async {
        loop {
            let put = run.hub.gate(&point);
            put.reached().await;
            if stated(&run.hub, "evt.builder.built").len() >= 2 {
                return Ok::<_, anyhow::Error>(());
            }
            put.open();
        }
    };
    tokio::select! {
        biased;
        ended = stop_before_save => ended?,
        ended = run.until(|hub| !landings(hub).is_empty()) => ended?,
    }
    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    assert!(saved["gates"].is_null(), "{saved}");
    assert_eq!(gates_of(&run.hub, 35), 4);

    let missing: Vec<_> = facts.into_iter().filter(|m| m.env.kind == late).collect();
    run.fleet.publish(&missing).await?;
    // Close `wide.hours` before restarting: both retry builds already passed and await tests,
    // so live gate judgment must recover the retry IDs (not treat #35 as fresh or resend #0).
    run.fleet.clock.set(stamp("20261218T073000Z"));
    let run = run.restarted().await?;
    let waiting_34 = |hub: &MemoryHub| {
        told(hub, 34).iter().any(|m| {
            row(m, 5).1.contains("passed on top of #35") || row(m, 1).1.contains("#35 is ahead")
        })
    };
    let testing_35 = |hub: &MemoryHub| {
        told(hub, 35)
            .iter()
            .any(|m| row(m, 5).1.contains("tests of "))
    };
    run.until(|hub| waiting_34(hub) && testing_35(hub)).await?;
    assert!(landings(&run.hub).is_empty());
    assert_eq!(gates_of(&run.hub, 35), 4);

    let main = run.fleet.rig.staged.main.clone();
    let built: std::collections::BTreeSet<String> = stated(&run.hub, "evt.builder.built")
        .into_iter()
        .filter_map(|m| m.body["id"].as_str().map(str::to_owned))
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    let retries: Vec<_> = stated(&run.hub, GATE)
        .into_iter()
        .filter(|m| seen.insert(m.env.id.clone()))
        .filter(|m| {
            m.body["issue"] == 35
                && m.body["unit"] == "contracts"
                && m.body["base"] == json!(main)
                && m.body["id"].as_str().is_some_and(|id| built.contains(id))
        })
        .collect();
    assert_eq!(retries.len(), 2);
    let (builder, tester) = (run.fleet.hub("builder"), run.fleet.hub("tester"));
    let (b, t) = (builder.as_ref(), tester.as_ref());
    for m in &retries {
        let [id, base, head] = ["id", "base", "head"].map(|k| m.body[k].as_str().unwrap());
        let tree = run.fleet.rig.primary.merge_tree(base, head).await?.unwrap();
        answer_gate(b, t, Work::Pass, m, id, &tree).await?;
    }
    run.until(|hub| landings(hub).len() == 2).await?;
    assert_eq!(landings(&run.hub), [35, 34]);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

/// With `stack_ahead > 0`, #34 (`contracts`) first receives late replies on both platforms
/// (setting `lane.untaken`). #35 (`release`, no packed inputs) is then queued before #34's
/// retry round, where both retries are recorded but lose their replies. Confirming every
/// retry build clears the stale `untaken` marker so #34 stays live ahead of #35.
#[tokio::test]
async fn late_then_lost_recorded_contracts_gate_clears_untaken_ahead_of_release() -> Result<()> {
    let lease = 3 * RETRY;
    let (fleet, hub, idle, ask_35) = contracts_and_release(
        "20261218T020000Z",
        Work::LateThenLost("contracts"),
        &format!("retry_seconds={RETRY}\nlease_seconds={lease}\ngates_ahead=6\nstack_ahead=3"),
    )
    .await?;

    let (lander, running) = fleet.start(fleet.site()).await?;
    let reply = fleet.ask("coordinator", fleet.landing()).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    let run = Run {
        fleet,
        hub,
        idle,
        lander,
        running,
    };
    designers(&run.fleet, &["designer"]).await?;
    let trigger = run.fleet.hub("lander").events_tail().await?.seq;
    ask_read(&run.fleet, trigger).await?;
    read(&run.fleet).await?;

    let held_35 = |hub: &MemoryHub| {
        told(hub, 35)
            .iter()
            .any(|m| row(m, 1).1.contains("#34 is ahead") && row(m, 5).0 == "holds")
    };
    let act = async {
        let mut asked_35 = Some(ask_35);
        for _ in 0..50 {
            tokio::select! {
                biased;
                () = run.hub.until(held_35) => return Ok::<_, anyhow::Error>(()),
                () = run.idle.notified() => {
                    run.fleet.clock.advance(seconds(RETRY));
                    if gates_of(&run.hub, 34) == 2
                        && let Some(ask) = asked_35.take()
                    {
                        let reply = run.fleet.ask("coordinator", ask).await?;
                        assert_eq!(reply.state, Said::Accepted, "{reply:?}");
                    }
                }
            }
        }
        anyhow::bail!("not done: landings={:?}", landings(&run.hub))
    };
    tokio::select! {
        biased;
        ended = act => ended?,
        ended = run.lander.work() => panic!("{ended:?}"),
    }
    assert!(landings(&run.hub).is_empty());
    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    let saved_gates = saved["gates"].as_array().unwrap();
    let pos_34 = saved_gates
        .iter()
        .position(|row| row["request"] == "land-34")
        .unwrap();
    let pos_35 = saved_gates
        .iter()
        .position(|row| row["request"] == "land-35")
        .unwrap();
    assert!(pos_34 < pos_35, "{saved_gates:?}");

    let recorded: std::collections::BTreeSet<String> = run
        .hub
        .writes()
        .into_iter()
        .filter_map(|w| w.name.strip_prefix("doc.builder.build.").map(str::to_owned))
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    let retries: Vec<_> = stated(&run.hub, GATE)
        .into_iter()
        .filter(|m| seen.insert(m.env.id.clone()))
        .filter(|m| {
            m.body["issue"] == 34
                && m.body["unit"] == "contracts"
                && m.body["id"]
                    .as_str()
                    .is_some_and(|id| recorded.contains(id))
        })
        .collect();
    assert_eq!(retries.len(), 2);
    let (builder, tester) = (run.fleet.hub("builder"), run.fleet.hub("tester"));
    let (b, t) = (builder.as_ref(), tester.as_ref());
    for m in &retries {
        let [id, base, head] = ["id", "base", "head"].map(|k| m.body[k].as_str().unwrap());
        let tree = run.fleet.rig.primary.merge_tree(base, head).await?.unwrap();
        answer_gate(b, t, Work::Pass, m, id, &tree).await?;
    }
    run.until(|hub| landings(hub).len() == 2).await?;
    assert_eq!(landings(&run.hub), [34, 35]);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

/// When #34's wide (`contracts`) gate requests time out with no build records, #34 is marked
/// untaken and the remaining segment for #35 (`demo`) still dispatches and lands.
#[tokio::test]
async fn silent_unrecorded_wide_gate_does_not_block_later_ordinary_ask() -> Result<()> {
    let files = ["contracts/a.json", "units/demo/src/a"];
    let wide = "at_once=1\nhours='01:00-07:00'";
    let at = "20261218T020000Z";
    let work = Work::SilentUnit("contracts");
    let (run, _) = start_wide(at, work, &files, wide, "").await?;
    let lease = 3 * RETRY;
    run.fleet.figures(&format!(
        "retry_seconds={RETRY}\nask_seconds={RETRY}\nlease_seconds={lease}\n\
         gates_ahead=6\nstack_ahead=3"
    ))?;
    designers(&run.fleet, &["designer"]).await?;
    let trigger = run.fleet.hub("lander").events_tail().await?.seq;
    ask_read(&run.fleet, trigger).await?;
    read(&run.fleet).await?;

    run.until(|hub| landings(hub) == [35]).await?;
    assert_eq!(landings(&run.hub), [35]);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

/// Restarting across an upgrade from pre-upgrade `gate-<digest>` request IDs recovers both
/// retried `contracts` builds awaiting tests even after `wide.hours` closes, keeping #35
/// ahead of #34 without resending the original IDs.
#[tokio::test]
async fn legacy_retried_contracts_gate_recovers_after_upgrade_past_hours() -> Result<()> {
    let files = ["units/demo/src/a", "contracts/a.json"];
    let wide = "at_once=1\nhours='01:00-07:00'";
    let late = "evt.forge.review";
    let at = "20261218T020000Z";
    let work = Work::LateThenBuilt("contracts");
    let (run, facts) = start_wide(at, work, &files, wide, late).await?;
    let lease = 3 * RETRY;
    run.fleet.figures(&format!(
        "retry_seconds={RETRY}\nlease_seconds={lease}\ngates_ahead=6\nstack_ahead=3"
    ))?;
    designers(&run.fleet, &["designer"]).await?;
    let trigger = run.fleet.hub("lander").events_tail().await?.seq;
    let head_35 = run.fleet.on("refs/pull/35/head").await?;
    contract_read_for(&run.fleet, trigger, 35, 13, &head_35).await?;

    let point = format!("put:{KEY}");
    let stop_before_save = async {
        loop {
            let put = run.hub.gate(&point);
            put.reached().await;
            if stated(&run.hub, "evt.builder.built").len() >= 2 {
                return Ok::<_, anyhow::Error>(());
            }
            put.open();
        }
    };
    tokio::select! {
        biased;
        ended = stop_before_save => ended?,
        ended = run.until(|hub| !landings(hub).is_empty()) => ended?,
    }
    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    assert!(saved["gates"].is_null(), "{saved}");
    assert_eq!(gates_of(&run.hub, 35), 4);

    // Rewrite both recorded retry docs to the pre-upgrade `gate-<digest>` envelope ID format.
    let builder = run.fleet.hub("builder");
    for key in builder.doc_keys("doc.builder.build.").await? {
        let doc = builder.doc_get(&key).await?.unwrap();
        let mut value = doc.value;
        let id = value["asked"]["request"]["env"]["id"].as_str().unwrap();
        let rest = id.strip_prefix("gate-").unwrap();
        let digest24 = rest.split_once('-').unwrap().1;
        let legacy = json!(format!("gate-{digest24}"));
        value["asked"]["request"]["env"]["id"] = legacy;
        builder.doc_update(&key, value, doc.revision).await?;
    }

    let missing: Vec<_> = facts.into_iter().filter(|m| m.env.kind == late).collect();
    run.fleet.publish(&missing).await?;
    run.fleet.clock.set(stamp("20261218T073000Z"));
    let run = run.restarted().await?;
    let waiting_34 = |hub: &MemoryHub| {
        told(hub, 34).iter().any(|m| {
            row(m, 5).1.contains("passed on top of #35") || row(m, 1).1.contains("#35 is ahead")
        })
    };
    let testing_35 = |hub: &MemoryHub| {
        told(hub, 35)
            .iter()
            .any(|m| row(m, 5).1.contains("tests of "))
    };
    run.until(|hub| waiting_34(hub) && testing_35(hub)).await?;
    assert!(landings(&run.hub).is_empty());
    assert_eq!(gates_of(&run.hub, 35), 4);

    let main = run.fleet.rig.staged.main.clone();
    let built: std::collections::BTreeSet<String> = stated(&run.hub, "evt.builder.built")
        .into_iter()
        .filter_map(|m| m.body["id"].as_str().map(str::to_owned))
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    let retries: Vec<_> = stated(&run.hub, GATE)
        .into_iter()
        .filter(|m| seen.insert(m.env.id.clone()))
        .filter(|m| {
            m.body["issue"] == 35
                && m.body["unit"] == "contracts"
                && m.body["base"] == json!(main)
                && m.body["id"].as_str().is_some_and(|id| built.contains(id))
        })
        .collect();
    assert_eq!(retries.len(), 2);
    let (builder, tester) = (run.fleet.hub("builder"), run.fleet.hub("tester"));
    let (b, t) = (builder.as_ref(), tester.as_ref());
    for m in &retries {
        let [id, base, head] = ["id", "base", "head"].map(|k| m.body[k].as_str().unwrap());
        let tree = run.fleet.rig.primary.merge_tree(base, head).await?.unwrap();
        answer_gate(b, t, Work::Pass, m, id, &tree).await?;
    }
    run.until(|hub| landings(hub).len() == 2).await?;
    assert_eq!(landings(&run.hub), [35, 34]);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

/// With `stack_ahead > 0`, #34's `contracts` requests are held in builder admission past the
/// reply deadline (no build record yet when #35 `release` dispatches), and finish recording
/// right after #35 is answered. #34's `pending` rows promote in place ahead of #35 and clear
/// the stale `untaken` marker so #35 does not land first and void #34's running gate.
#[tokio::test]
async fn delayed_admission_for_contracts_gate_keeps_order_ahead_of_release() -> Result<()> {
    let run = asked_pair("20261218T020000Z", Work::DelayedRecord("contracts"), None).await?;

    let held_35 = |hub: &MemoryHub| {
        told(hub, 35)
            .iter()
            .any(|m| row(m, 1).1.contains("#34 is ahead") && row(m, 5).0 == "holds")
    };
    run.until(held_35).await?;
    assert!(landings(&run.hub).is_empty());
    let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
    let saved_gates = saved["gates"].as_array().unwrap();
    let pos_34 = saved_gates
        .iter()
        .position(|row| row["request"] == "land-34")
        .unwrap();
    let pos_35 = saved_gates
        .iter()
        .position(|row| row["request"] == "land-35")
        .unwrap();
    assert!(pos_34 < pos_35, "{saved_gates:?}");
    assert!(
        saved_gates
            .iter()
            .all(|row| !row["pending"].as_bool().unwrap_or(false)),
        "{saved_gates:?}"
    );

    finish_unit(&run, 34, "contracts").await?;
    run.until(|hub| landings(hub).len() == 2).await?;
    assert_eq!(landings(&run.hub), [34, 35]);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

async fn wait_for(run: &Run, done: impl Fn(&MemoryHub) -> bool) -> Result<()> {
    for _ in 0..50 {
        tokio::select! {
            biased;
            () = run.hub.until(&done) => return Ok(()),
            () = run.idle.notified() => run.fleet.clock.advance(seconds(RETRY)),
        }
    }
    anyhow::bail!("not done: landings={:?}", landings(&run.hub))
}

/// With `stack_ahead > 0`, #34's `contracts` requests time out with no build records (writing
/// `pending: true` rows ahead of #35 `release`), and are later confirmed through an accepted
/// retry reply rather than `reconcile_wide_gates`. The reply path promotes #34's `pending`
/// rows in place ahead of #35 so #35 holds behind #34 even if #35 finishes first.
#[tokio::test]
async fn pending_contracts_confirmed_by_retry_reply_keeps_order_ahead_of_release() -> Result<()> {
    let run = asked_pair(
        "20261218T020000Z",
        Work::DelayedReply("contracts", "release"),
        None,
    )
    .await?;

    let promoted_34 = |hub: &MemoryHub| {
        hub.writes()
            .into_iter()
            .rev()
            .find(|w| w.name == KEY)
            .and_then(|w| w.value["gates"].as_array().cloned())
            .is_some_and(|gates| {
                let live = |r: &Value| {
                    r["request"] == "land-34" && !r["pending"].as_bool().unwrap_or(false)
                };
                let has_35 = gates.iter().any(|r| r["request"] == "land-35");
                gates.iter().any(live) && has_35
            })
    };
    let held_35 = |hub: &MemoryHub| {
        told(hub, 35)
            .iter()
            .any(|m| row(m, 1).1.contains("#34 is ahead") && row(m, 5).0 == "holds")
    };
    let act = async {
        wait_for(&run, promoted_34).await?;
        let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
        let saved_gates = saved["gates"].as_array().unwrap();
        let pos_34 = saved_gates
            .iter()
            .position(|r| r["request"] == "land-34")
            .unwrap();
        let pos_35 = saved_gates
            .iter()
            .position(|r| r["request"] == "land-35")
            .unwrap();
        assert!(pos_34 < pos_35, "{saved_gates:?}");
        assert!(
            saved_gates
                .iter()
                .all(|r| !r["pending"].as_bool().unwrap_or(false)),
            "{saved_gates:?}"
        );

        finish_unit(&run, 35, "release").await?;
        wait_for(&run, held_35).await?;
        assert!(landings(&run.hub).is_empty());

        finish_unit(&run, 34, "contracts").await?;
        wait_for(&run, |hub| landings(hub).len() == 2).await?;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        ended = act => ended?,
        ended = run.lander.work() => panic!("{ended:?}"),
    }
    assert_eq!(landings(&run.hub), [34, 35]);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

/// With `stack_ahead > 0`, #34's `contracts` requests time out right as `wide.hours` closes,
/// so #35 (`release`) starts while #34 is deferred past hours (`lane.wide_idle` set). When
/// #34's delayed build records then appear before #35 lands, `reconcile_wide_gates` clears
/// `lane.wide_idle` as well as `lane.untaken` so #35 holds behind #34 and lands second.
#[tokio::test]
async fn delayed_admission_after_window_close_clears_wide_idle_ahead_of_release() -> Result<()> {
    let run = asked_pair(
        "20261218T065930Z",
        Work::SilentAndSlow("contracts", "release"),
        None,
    )
    .await?;

    let deferred_34 = |hub: &MemoryHub| {
        let building = |m: &Message| row(m, 5).1.contains("build ");
        says_line5(hub, 34, "wait until") && told(hub, 35).iter().any(building)
    };
    let held_35 = |hub: &MemoryHub| {
        told(hub, 35)
            .iter()
            .any(|m| row(m, 1).1.contains("#34 is ahead") && row(m, 5).0 == "holds")
    };
    let act = async {
        wait_for(&run, deferred_34).await?;
        // Record delayed admission for #34's Round 1 requests while #34 is in `lane.wide_idle`.
        let builder = run.fleet.hub("builder");
        let mut seen = std::collections::BTreeSet::new();
        let reqs_34: Vec<_> = stated(&run.hub, GATE)
            .into_iter()
            .filter(|m| seen.insert(m.env.id.clone()))
            .filter(|m| m.body["issue"] == 34 && m.body["unit"] == "contracts")
            .collect();
        assert_eq!(reqs_34.len(), 2);
        for m in &reqs_34 {
            let id = m.body["id"].as_str().unwrap();
            let key = format!("doc.builder.build.{id}");
            let queued = json!({"id":id,"status":"queued","asked":{"request":m.to_json()}});
            builder.doc_create(&key, queued).await?;
        }

        // Finishing #35 triggers the next round on the same live Lane while still past hours.
        finish_unit(&run, 35, "release").await?;
        wait_for(&run, held_35).await?;
        assert!(landings(&run.hub).is_empty());
        let saved = run.fleet.hub("lander").doc_get(KEY).await?.unwrap().value;
        let saved_gates = saved["gates"].as_array().unwrap();
        let pos_34 = saved_gates
            .iter()
            .position(|r| r["request"] == "land-34")
            .unwrap();
        let pos_35 = saved_gates
            .iter()
            .position(|r| r["request"] == "land-35")
            .unwrap();
        assert!(pos_34 < pos_35, "{saved_gates:?}");
        assert!(
            saved_gates
                .iter()
                .all(|r| !r["pending"].as_bool().unwrap_or(false)),
            "{saved_gates:?}"
        );

        finish_unit(&run, 34, "contracts").await?;
        wait_for(&run, |hub| landings(hub).len() == 2).await?;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        ended = act => ended?,
        ended = run.lander.work() => panic!("{ended:?}"),
    }
    assert_eq!(landings(&run.hub), [34, 35]);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}

/// hgl-ai#5795: as above, but the retry of #34 is accepted for Linux and late for macOS. The
/// running Linux build keeps #34 ahead of #35, in one run and after a restart alike.
#[tokio::test]
async fn pending_contracts_mixed_replies_keep_release_behind_running_linux_across_restart()
-> Result<()> {
    for restart in [false, true] {
        let work = Work::DelayedMixed("contracts", "release");
        let mut run = asked_pair("20261218T020000Z", work, None).await?;

        // The first saved row of each, once #34 is no longer `pending`.
        let promoted = |hub: &MemoryHub| {
            let saved = hub.writes().into_iter().rfind(|w| w.name == KEY);
            let gates = saved.and_then(|w| w.value["gates"].as_array().cloned());
            let gates = gates.unwrap_or_default();
            let at = |ask: &str| gates.iter().position(|row| row["request"] == ask);
            let (first, then) = (at("land-34"), at("land-35"));
            first.is_some_and(|at| gates[at]["pending"].is_null())
                && then.is_some_and(|then| first < Some(then))
        };
        let held_35 = |hub: &MemoryHub| {
            told(hub, 35)
                .iter()
                .any(|m| row(m, 1).1.contains("#34 is ahead") && row(m, 5).0 == "holds")
        };
        if restart {
            run.until(promoted).await?;
            run = run.restarted().await?;
        }
        let act = async {
            wait_for(&run, promoted).await?;
            finish_unit(&run, 35, "release").await?;
            wait_for(&run, |hub| held_35(hub) || !landings(hub).is_empty()).await?;
            assert!(landings(&run.hub).is_empty(), "restart={restart}");
            // macOS goes on being late, and #35 goes on waiting.
            let before = gates_of(&run.hub, 34);
            wait_for(&run, |hub| gates_of(hub, 34) > before + 1).await
        };
        tokio::select! {
            biased;
            ended = act => ended?,
            ended = run.lander.work() => panic!("{ended:?}"),
        }
        assert!(landings(&run.hub).is_empty(), "restart={restart}");
        assert!(promoted(&run.hub), "restart={restart}");
        assert!(stated(&run.hub, REFUSED).is_empty(), "restart={restart}");
        run.running.stop().await?;
    }
    Ok(())
}

/// hgl-ai#5194: Linux records the build of life 42 after the time-out, and 57 joins. After a
/// restart that build keeps #34 ahead of #35, whose gate has passed: from the `pending` rows,
/// and from rows that the lander before it promoted.
#[tokio::test]
async fn a_gate_of_an_earlier_life_keeps_release_behind_across_restart() -> Result<()> {
    let row_34 = |hub: &MemoryHub, pending: bool| {
        let saved = hub.writes().into_iter().rfind(|w| w.name == KEY);
        let gates = saved.and_then(|w| w.value["gates"].as_array().cloned());
        gates.is_some_and(|gates| {
            let of = |row: &&Value| row["request"] == "land-34";
            let own: Vec<_> = gates.iter().filter(of).collect();
            !own.is_empty() && own.iter().all(|row| (row["pending"] == true) == pending)
        })
    };
    for promoted in [false, true] {
        let work = Work::SilentAndSlow("contracts", "release");
        let run = asked_pair("20261218T020000Z", work, Some(42)).await?;
        run.until(|hub| row_34(hub, true) && gates_of(hub, 35) > 0)
            .await?;
        let of_42 = stated(&run.hub, GATE).into_iter().find(|m| {
            m.body["unit"] == "contracts" && m.body["platform"] == "linux" && m.body["life"] == 42
        });
        let of_42 = of_42.unwrap();
        let mut ask = run.fleet.landing().id("land-34-57");
        ask.body["life"] = json!(57);
        let reply = run.fleet.ask("coordinator", ask).await?;
        assert_eq!(reply.value.unwrap()["request"], "land-34");
        let id = of_42.body["id"].as_str().unwrap();
        let key = format!("doc.builder.build.{id}");
        let queued = json!({"id":id,"status":"queued","asked":{"request":of_42.to_json()}});
        run.fleet.hub("builder").doc_create(&key, queued).await?;
        if promoted {
            run.until(|hub| row_34(hub, false)).await?;
        }
        finish_unit(&run, 35, "release").await?;
        let run = run.restarted().await?;
        let before = told(&run.hub, 35).len();
        let held_35 = |hub: &MemoryHub| {
            told(hub, 35)[before..]
                .iter()
                .any(|m| row(m, 1).1.contains("#34 is ahead") && row(m, 5).0 == "holds")
        };
        run.until(|hub| held_35(hub) || !landings(hub).is_empty())
            .await?;
        assert!(landings(&run.hub).is_empty(), "promoted={promoted}");
        assert!(row_34(&run.hub, false), "promoted={promoted}");

        finish_unit(&run, 34, "contracts").await?;
        run.until(|hub| landings(hub).len() == 2).await?;
        assert_eq!(landings(&run.hub), [34, 35], "promoted={promoted}");
        assert!(stated(&run.hub, REFUSED).is_empty());
        run.running.stop().await?;
    }
    Ok(())
}

/// hgl-ai#5194: the gate of an ordinary unit. Its first requests were late, and the builder
/// recorded a retry. A restarted lander sends that again, not the first one.
#[tokio::test]
async fn a_restart_replays_the_recorded_retry_of_a_unit_gate() -> Result<()> {
    let files = ["units/demo/src/a"];
    let wide = "at_once=1\nhours='01:00-07:00'";
    let work = Work::LateThenLost("demo");
    let (run, _) = start_wide("20261218T020000Z", work, &files, wide, "").await?;
    let mut ask = run.fleet.landing().id("land-34-57");
    ask.body["life"] = json!(57);
    let reply = run.fleet.ask("coordinator", ask).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    let recorded = |hub: &MemoryHub| -> std::collections::BTreeSet<String> {
        let writes = hub.writes().into_iter();
        writes
            .filter_map(|w| w.name.strip_prefix("doc.builder.build.").map(str::to_owned))
            .collect()
    };
    run.until(|hub| !recorded(hub).is_empty()).await?;
    let retries = recorded(&run.hub);
    // No look lists the whole bucket for an ask.
    let listing = run.hub.gate("keys:doc.builder.build.20261218-020000-");
    let run = run.restarted().await?;
    let before = stated(&run.hub, GATE).len();
    tokio::select! {
        biased;
        () = listing.reached() => panic!("a listing of the builds for one ask"),
        done = run.until(|hub| stated(hub, GATE).len() > before) => done?,
    }
    for m in &stated(&run.hub, GATE)[before..] {
        assert_eq!(m.body["life"], 57);
        assert!(retries.contains(m.body["id"].as_str().unwrap()), "{m:?}");
    }
    assert_eq!(recorded(&run.hub), retries);
    run.running.stop().await?;
    Ok(())
}

/// hgl-ai#5798: a new head B with the same tree replaces the head A of #34 while the builder
/// still admits the gate of A, or (the control) has just recorded it. Each build of A is
/// stopped before the new visit is saved, also by a lander that did not send the requests. So
/// the pass of A, which comes first, starts no tests, and B lands on builds that reuse it.
#[tokio::test]
async fn a_gate_admitted_after_head_replacement_cannot_start_tests() -> Result<()> {
    for recorded in [false, true] {
        let files = ["contracts/a.json"];
        let wide = "at_once=1\nhours='01:00-07:00'";
        let work = Work::Replaced("contracts", recorded);
        let (run, facts) = start_wide("20261218T020000Z", work, &files, wide, "").await?;
        let lease = 3 * RETRY;
        run.fleet.figures(&format!(
            "retry_seconds={RETRY}\nask_seconds={RETRY}\nlease_seconds={lease}\ngates_ahead=6"
        ))?;
        designers(&run.fleet, &["designer"]).await?;
        let trigger = run.fleet.hub("lander").events_tail().await?.seq;
        ask_read(&run.fleet, trigger).await?;
        read(&run.fleet).await?;
        let asked = |hub: &MemoryHub| {
            let saved = hub.writes().into_iter().rfind(|w| w.name == KEY);
            saved.is_some_and(|w| {
                let row = &w.value["gates"][0];
                row.is_object() && (row["pending"] == true) != recorded
            })
        };
        run.until(asked).await?;
        let old: std::collections::BTreeSet<String> = stated(&run.hub, GATE)
            .iter()
            .map(|m| m.body["id"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(old.len(), 2);

        let ws = &run.fleet.rig.primary;
        let staged = &run.fleet.rig.staged;
        let tree = ws.tree_of(&staged.head).await?;
        let who = CommitIdentity {
            name: "test".into(),
            email: "test@example.invalid".into(),
        };
        let next = ws
            .commit_tree(&tree, &[&staged.main], "again", &who, Time::UNIX_EPOCH)
            .await?;
        let visit = commit(ws, &[&run.fleet.rig.visit], "visit-2").await?;
        for (name, to) in [
            (SOURCE, &next),
            ("refs/pull/34/head", &next),
            (VISIT, &visit),
        ] {
            ws.run_checked(&["update-ref", name, to], None, None)
                .await?;
        }
        // The entry of the old head is gone before the lander has seen the push.
        let ask = run.fleet.landing_of("land-34-again", 34, &next);
        let reply = run.fleet.ask("coordinator", ask).await?;
        assert_eq!(reply.state, Said::Accepted, "{reply:?}");
        let mut pushed = for_other(&facts, &staged.head, &next, 0);
        let opened = |m: &&mut Message| m.body["kind"] == "pull-request-opened";
        let push = pushed.iter_mut().find(opened).unwrap();
        push.body["kind"] = json!("pull-request-synchronized");
        push.body["push"] = json!(1001);
        run.fleet.publish(std::slice::from_ref(push)).await?;
        let run = run.restarted().await?;
        let named = json!(visit_of(&visit, 34));
        let seen =
            |name: &str, value: &Value| name == VISITS && value["seen"]["34"]["visit"] == named;
        run.until(|hub| hub.writes().iter().any(|w| seen(&w.name, &w.value)))
            .await?;
        // What B has to prove comes after its visit.
        pushed.retain(|m| m.body["kind"] != "pull-request-synchronized");
        for turn in pushed
            .iter_mut()
            .filter(|m| m.env.kind == "evt.bridge.turn")
        {
            let id = turn.body["id"].as_str().unwrap();
            turn.body["id"] = json!(format!("{}2", &id[..id.len() - 1]));
            turn.body["start_head"] = json!(run.fleet.rig.staged.head);
        }
        run.fleet.publish(&pushed).await?;
        let trigger = run.fleet.hub("lander").events_tail().await?.seq;
        contract_read_for(&run.fleet, trigger, 34, 12, &next).await?;
        run.until(|hub| landings(hub) == [34]).await?;

        let writes = run.hub.writes();
        let saved = writes.iter().position(|w| seen(&w.name, &w.value)).unwrap();
        let stopped: std::collections::BTreeSet<String> = writes[..saved]
            .iter()
            .filter_map(|w| w.name.strip_prefix("doc.lander.cancel.").map(str::to_owned))
            .collect();
        assert_eq!(stopped, old, "recorded={recorded}");
        let last = |prefix: &str| -> Vec<Value> {
            let mut docs = std::collections::BTreeMap::new();
            for w in writes.iter().filter(|w| w.name.starts_with(prefix)) {
                docs.insert(&w.name, w.value.clone());
            }
            docs.into_values().collect()
        };
        let reason = json!(format!("ended: replaced by {next}"));
        let stops = last("doc.lander.cancel.");
        assert!(stops.iter().all(|stop| stop["reason"] == reason));
        let (of_old, of_new): (Vec<_>, Vec<_>) = last("doc.builder.build.")
            .into_iter()
            .partition(|b| old.contains(b["id"].as_str().unwrap()));
        assert_eq!((of_old.len(), of_new.len()), (2, 2));
        assert!(of_old.iter().all(|b| b["status"] == "pass"));
        let reused: std::collections::BTreeSet<_> = of_new
            .iter()
            .map(|b| b["reused"]["from"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(reused, old);
        let runs = last("doc.tester.run.");
        assert_eq!(runs.len(), 2, "recorded={recorded}");
        assert!(runs.iter().all(|run| run["head"] == json!(next)));
        run.running.stop().await?;
    }
    Ok(())
}

/// hgl-ai#5194: 57 and then 42 join while the gate without a life runs. After a restart past
/// `wide.hours` the gate of 57 is asked for, as the ask has begun, and nothing names 42. The
/// pass of the first gate still counts.
#[tokio::test]
async fn joined_asks_give_each_new_gate_the_greatest_life() -> Result<()> {
    let files = ["contracts/a.json"];
    let wide = "at_once=1\nhours='01:00-07:00'";
    let work = Work::Slow("contracts");
    let (run, _) = start_wide("20261218T020000Z", work, &files, wide, "").await?;
    designers(&run.fleet, &["designer"]).await?;
    let trigger = run.fleet.hub("lander").events_tail().await?.seq;
    ask_read(&run.fleet, trigger).await?;
    read(&run.fleet).await?;
    run.until(|hub| says_line5(hub, 34, "linux-x86_64: build "))
        .await?;
    assert_eq!(gates_of(&run.hub, 34), 2);
    for life in [57, 42] {
        let mut ask = run.fleet.landing().id(format!("land-34-{life}"));
        ask.body["life"] = json!(life);
        let reply = run.fleet.ask("coordinator", ask).await?;
        assert_eq!(reply.state, Said::Accepted, "{reply:?}");
        assert_eq!(reply.value.unwrap()["request"], "land-34");
    }
    run.fleet.clock.set(stamp("20261218T073000Z"));
    let run = run.restarted().await?;
    run.until(|hub| gates_of(hub, 34) == 4).await?;
    let mut seen = std::collections::BTreeSet::new();
    let mut gates = stated(&run.hub, GATE);
    gates.retain(|m| seen.insert(m.env.id.clone()));
    let (first, later): (Vec<_>, Vec<_>) = gates
        .into_iter()
        .partition(|m| m.body.get("life").is_none());
    assert_eq!((first.len(), later.len()), (2, 2));
    assert!(later.iter().all(|m| m.body["life"] == 57));

    let (builder, tester) = (run.fleet.hub("builder"), run.fleet.hub("tester"));
    for m in &first {
        let [id, base, head] = ["id", "base", "head"].map(|k| m.body[k].as_str().unwrap());
        let tree = run.fleet.rig.primary.merge_tree(base, head).await?.unwrap();
        answer_gate(builder.as_ref(), tester.as_ref(), Work::Pass, m, id, &tree).await?;
    }
    run.until(|hub| landings(hub) == [34]).await?;
    assert_eq!(gates_of(&run.hub, 34), 4);
    assert!(stated(&run.hub, REFUSED).is_empty());
    run.running.stop().await?;
    Ok(())
}
