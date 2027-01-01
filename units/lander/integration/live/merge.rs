//! The operator's `merge`: one head lands whatever it lacks (#4306).
use super::renew::{
    aside, ask_35, attempt_of, record, refusal, renew, second_change, settings_at_identity,
};
use super::repository::{change, set_up};
use super::*;

pub(super) fn over(fleet: &Fleet, id: &str) -> Draft {
    over_of(id, 34, &fleet.rig.staged.head)
}

fn over_of(id: &str, pr: u64, head: &str) -> Draft {
    let item = json!({"repo":"demo","pr":pr,"head":head});
    let body = json!({"way":"merge","item":item,"reason":"no builder,\nand no reviewer"});
    Draft::new("req.lander.override", body).id(id)
}

/// The head as a whole unit, with its `unit.toml`.
async fn whole_unit(fleet: &mut Fleet) -> Result<()> {
    let (ws, main) = (fleet.rig.primary.clone(), fleet.rig.staged.main.clone());
    let manifest = "name = \"demo\"\nplatforms = [\"linux-x86_64\"]\n";
    let files = [
        ("a", "1\n"),
        ("b", "2\n"),
        ("tests.toml", TESTS),
        ("unit.toml", manifest),
    ];
    let head = unit_commit(&ws, &[&main], "demo", &files).await?;
    for name in [SOURCE, "refs/pull/34/head"] {
        ws.run_checked(&["update-ref", name, &head], None, None)
            .await?;
    }
    let remote = &fleet.rig.remote;
    fleet.rig.staged = remote.stage(34, &main, &head, Time::UNIX_EPOCH).await?;
    Ok(())
}

/// The gate gives no answer and there is no review.
#[tokio::test]
async fn an_ask_that_waits_for_good_lands_by_the_command_of_its_status() -> Result<()> {
    let (mut fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    whole_unit(&mut fleet).await?;
    let mut facts = fleet.facts().await?;
    facts.retain(|m| m.env.kind != "evt.roles.receipt");
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let head = fleet.rig.staged.head.clone();
    let command = format!("hgl-ai land override merge demo#34 {head} --reason TEXT");
    let act = async {
        hub.until(|hub| {
            let last = stated(hub, STATUS).pop();
            last.is_some_and(|m| row(&m, 4).0 == "holds")
        })
        .await;
        let last = stated(&hub, STATUS).pop().unwrap();
        assert_eq!(row(&last, 2).0, "missing");
        assert!(row(&last, 8).1.contains(&command), "{}", last.body);
        assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
        let reply = fleet.ask("operator", over(&fleet, "merge-1")).await?;
        assert_eq!(reply.state, Said::Done, "{reply:?}");
        // Its ask has what it asked for.
        hub.until(landed).await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    let events = stated(&hub, LANDED);
    assert_eq!(events.len(), 1);
    let (body, about) = (&events[0].body, events[0].env.about.as_ref().unwrap());
    assert_eq!((about.pr, about.issue), (Some(34), Some(12)));
    assert_eq!(about.head.as_ref(), Some(&head));
    assert_eq!(body["mark"], "override");
    assert_eq!(body["merge"]["previous_main"], fleet.rig.staged.main);
    assert_eq!(fleet.on(MAIN).await?, body["merge"]["merge_commit"]);
    let units = json!([{"unit":"demo","platforms":["linux-x86_64"]}]);
    assert_eq!(body["units"], units);
    let said = &body["override"];
    assert_eq!(said["request"], "merge-1");
    assert_eq!(said["by"], "operator");
    assert_eq!(said["reason"], "no builder, and no reviewer");
    let unmet: Vec<_> = said["unmet"].as_array().unwrap().iter().collect();
    for name in ["receipt", "gate"] {
        let line = unmet.iter().find(|l| l["name"] == name);
        assert_eq!(line.unwrap()["status"], "missing", "{said}");
    }
    assert!(unmet.iter().all(|l| l["name"] != "findings"), "{said}");
    let status = stated(&hub, STATUS);
    let own = status.iter().find(|m| m.body["request"] == "merge-1");
    assert!(own.unwrap().body.get("queue").is_none());
    let kept = record(&hub, "merge-1");
    assert_eq!(kept["outcome"], "done");
    let set_aside = kept["set_aside"].as_array().unwrap();
    assert!(set_aside.contains(&json!("gate: missing")), "{kept}");
    let tried = attempts(&fleet.rig.primary);
    let land = &tried.last().unwrap()["land"];
    assert_eq!(land["by"], "override");
    assert!(land.get("evidence").is_none());
    assert!(stated(&hub, REFUSED).is_empty());
    running.stop().await?;
    Ok(())
}

/// Run `act` with the overrides served, and no landing loop.
pub(super) async fn serving<T>(
    lander: &Arc<Lander>,
    act: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        done = act => done,
        ended = lander.merges() => panic!("{ended:?}"),
    }
}

/// What an override does not set aside.
#[tokio::test]
async fn a_moved_head_a_conflict_or_a_landed_head_is_refused() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let (ws, s) = (&fleet.rig.primary, &fleet.rig.staged);
    let point = async |name: &str, to: &str| {
        let args = ["update-ref", name, to];
        ws.run_checked(&args, None, None).await
    };
    let other = [("a", "1\n"), ("b", "other\n"), ("tests.toml", TESTS)];
    let other = unit_commit(ws, &[&s.main], "demo", &other).await?;
    let act = async {
        point(SOURCE, &other).await?;
        let why = refusal(fleet.ask("operator", over(&fleet, "moved")).await?);
        assert!(why.contains("the pull request head moved to"), "{why}");
        point(SOURCE, &s.head).await?;

        point(MAIN, &other).await?;
        let why = refusal(fleet.ask("operator", over(&fleet, "conflict")).await?);
        assert!(why.contains("conflicts with main"), "{why}");
        assert_eq!(fleet.on(MAIN).await?, other);

        point(MAIN, &s.head).await?;
        let why = refusal(fleet.ask("operator", over(&fleet, "landed")).await?);
        assert!(why.contains("already on main"), "{why}");
        Ok(())
    };
    serving(&lander, act).await?;
    assert!(stated(&hub, LANDED).is_empty());
    assert!(attempts(ws).is_empty());
    running.stop().await?;
    Ok(())
}

/// The answer. The time of each retry of the kit comes at once.
async fn answered(fleet: &Fleet, running: &mut Running, request: Draft) -> Result<Reply> {
    let ask = fleet.ask("operator", request);
    tokio::pin!(ask);
    loop {
        let seen = running.status().deferred.len();
        tokio::select! {
            biased;
            reply = &mut ask => return reply,
            _ = running.wait(move |s| s.deferred.len() > seen) => {
                fleet.clock.advance(seconds(RETRY));
            }
        }
    }
}

#[tokio::test]
async fn an_override_cut_short_at_any_write_lands_once() -> Result<()> {
    for point in [KEY, QUEUE, LANDED] {
        for after in 0.. {
            let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
            let (lander, mut running) = fleet.start(fleet.site()).await?;
            hub.cut(point, after);
            let act = answered(&fleet, &mut running, over(&fleet, "merge-1"));
            let reply = serving(&lander, act).await?;
            assert_eq!(reply.state, Said::Done, "{point} {after} {reply:?}");
            let events = stated(&hub, LANDED);
            assert_eq!(events.len(), 1, "{point} {after}");
            let merge = &events[0].body["merge"]["merge_commit"];
            assert_eq!(fleet.on(MAIN).await?, *merge);
            assert_eq!(attempt_of(&hub)["state"], "Finished");
            let whole = running.status().deferred.is_empty();
            running.stop().await?;
            if whole {
                assert!(after > 0, "{point}");
                break;
            }
        }
    }
    Ok(())
}

/// Counts the workspaces that it gives. `cut`: a Git command was killed in each.
struct Counting {
    site: Box<dyn Site>,
    made: Arc<Mutex<u32>>,
    cut: bool,
}

#[async_trait]
impl Site for Counting {
    async fn remotes(
        &self,
        repo: &str,
        s: &Settings,
        held: Option<&Remotes>,
    ) -> Result<Option<Remotes>> {
        let new = self.site.remotes(repo, s, held).await?;
        *self.made.lock().unwrap() += u32::from(new.is_some());
        if let Some(new) = new.as_ref().filter(|_| self.cut) {
            let args = ["-c", "alias.die=!kill -KILL $PPID", "die"];
            let out = new.ws.run_raw(&args, None, None).await?;
            anyhow::ensure!(out.status.code().is_none(), "git was not killed");
        }
        Ok(new)
    }
}

#[tokio::test]
async fn the_repeats_of_an_unsettled_override_share_one_workspace() -> Result<()> {
    assert_eq!(workspaces_of_four_tries(false).await?, 1);
    Ok(())
}

/// The killed command can have left a lock.
#[tokio::test]
async fn a_workspace_where_git_was_killed_serves_no_other_repeat() -> Result<()> {
    assert_eq!(workspaces_of_four_tries(true).await?, 4);
    Ok(())
}

/// The landing is not stated, and then the forge has another identity for a while. The
/// fourth try settles it.
async fn workspaces_of_four_tries(cut: bool) -> Result<u32> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let made = Arc::new(Mutex::new(0));
    let site = Box::new(Counting {
        site: fleet.site(),
        made: made.clone(),
        cut,
    });
    let (lander, mut running) = fleet.start(site).await?;
    hub.cut(LANDED, 0);
    let act = async {
        let ask = fleet.ask("operator", over(&fleet, "merge-1"));
        tokio::pin!(ask);
        for repeat in 1..=3 {
            tokio::select! {
                biased;
                reply = &mut ask => panic!("answered before it was settled: {reply:?}"),
                _ = running.wait(move |s| s.deferred.len() >= repeat) => {}
            }
            if repeat == 1 {
                renew(&fleet)?;
            }
            if repeat == 3 {
                let id = fleet.rig.primary.path().join("hooks/id");
                std::fs::write(id, &fleet.rig.receiver)?;
            }
            fleet.clock.advance(seconds(RETRY));
        }
        ask.await
    };
    let reply = serving(&lander, act).await?;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    assert_eq!(stated(&hub, LANDED).len(), 1);
    running.stop().await?;
    let made = *made.lock().unwrap();
    Ok(made)
}

/// The landing loop has a mark for its next attempt, and an ask that waits.
#[tokio::test]
async fn an_override_that_pushes_nothing_leaves_the_mark_of_the_loop() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let (head, _) = second_change(&fleet).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let judged = |hub: &MemoryHub, pr: u64| stated(hub, STATUS).iter().any(|m| m.body["pr"] == pr);
    let act = async {
        hub.until(|hub| judged(hub, 34)).await;
        let mark = fleet.on(MARK).await?;
        let moved = over_of("moved", 34, &head);
        let why = refusal(fleet.ask("operator", moved).await?);
        assert!(why.contains("the pull request head moved to"), "{why}");
        // A round after it, past the place where a mark is taken.
        ask_35(&fleet, &head).await?;
        hub.until(|hub| judged(hub, 35)).await;
        assert_eq!(fleet.on(MARK).await?, mark);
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

/// The override lands one head while an ask for another waits.
#[tokio::test]
async fn an_ask_for_another_head_than_the_one_that_landed_is_refused() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let s = &fleet.rig.staged;
    let other = [("a", "1\n"), ("b", "other\n"), ("tests.toml", TESTS)];
    let other = unit_commit(&fleet.rig.primary, &[&s.main], "demo", &other).await?;
    let ask = fleet.landing_of("land-other", 34, &other);
    let reply = fleet.ask("coordinator", ask).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    let reply = serving(&lander, fleet.ask("operator", over(&fleet, "merge-1"))).await?;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    assert_eq!(fleet.asks().await?.as_array().unwrap().len(), 1);
    until(&lander, &hub, ended).await;
    let refused = stated(&hub, REFUSED);
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].body["request"], "land-other");
    let about = refused[0].env.about.as_ref().unwrap();
    assert_eq!(about.head.as_ref(), Some(&other));
    assert_eq!(stated(&hub, LANDED).len(), 1);
    running.stop().await?;
    Ok(())
}

/// The forge gets another identity after this write of the journal fails.
/// `false`: that write left no attempt that waits for its push.
async fn set_aside_after(after: usize) -> Result<bool> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let (lander, mut running) = fleet.start(fleet.site()).await?;
    hub.cut(KEY, after);
    let act = async {
        let ask = fleet.ask("operator", over(&fleet, "merge-1"));
        tokio::pin!(ask);
        tokio::select! {
            biased;
            reply = &mut ask => panic!("no write left the attempt open: {reply:?}"),
            _ = running.wait(|s| !s.deferred.is_empty()) => {}
        }
        let open = match hub.writes().iter().any(|w| w.name == KEY) {
            true => attempt_of(&hub),
            false => Value::Null,
        };
        if open["state"] != "Dispatched" || fleet.on(MAIN).await? != fleet.rig.staged.main {
            return Ok(false);
        }
        let renewed = renew(&fleet)?;
        let reply = aside(&fleet, "aside", &open, &[("outcome", "missed")]).await?;
        assert_eq!(reply.state, Said::Done, "{reply:?}");
        assert_eq!(attempt_of(&hub), Value::Null);
        // A later drop does not make it forget that before the kit asks again.
        fleet.ask("coordinator", fleet.landing()).await?;
        dropped(&fleet, "land-34", "drop-other").await?;
        fleet.clock.advance(seconds(RETRY));
        let why = refusal(ask.await?);
        assert!(
            why.contains("set the attempt of this override aside"),
            "{why}"
        );
        assert!(stated(&hub, LANDED).is_empty());
        // The next one names the new identity.
        let reply = fleet.ask("operator", over(&fleet, "merge-2")).await?;
        assert_eq!(reply.state, Said::Done, "{reply:?}");
        assert_eq!(attempt_of(&hub)["primary"], renewed);
        assert_eq!(stated(&hub, LANDED).len(), 1);
        Ok(true)
    };
    let done = serving(&lander, act).await?;
    running.stop().await?;
    Ok(done)
}

#[tokio::test]
async fn an_override_that_cannot_be_settled_is_set_aside() -> Result<()> {
    let mut after = 0;
    while !set_aside_after(after).await? {
        after += 1;
    }
    Ok(())
}

/// This write of the journal fails, and another override lands before the kit asks
/// again. `false`: the first had no push that `main` holds then.
async fn followed_after(after: usize) -> Result<bool> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let (lander, mut running) = fleet.start(fleet.site()).await?;
    hub.cut(KEY, after);
    let act = async {
        let ask = fleet.ask("operator", over(&fleet, "merge-1"));
        tokio::pin!(ask);
        tokio::select! {
            biased;
            reply = &mut ask => panic!("no write left the push unsettled: {reply:?}"),
            _ = running.wait(|s| !s.deferred.is_empty()) => {}
        }
        let first = fleet.on(MAIN).await?;
        if first == fleet.rig.staged.main {
            return Ok(false);
        }
        let (head, _) = second_change(&fleet).await?;
        let next = over_of("merge-2", 35, &head);
        let reply = fleet.ask("operator", next).await?;
        assert_eq!(reply.state, Said::Done, "{reply:?}");
        assert_ne!(fleet.on(MAIN).await?, first);
        fleet.clock.advance(seconds(RETRY));
        let reply = ask.await?;
        assert_eq!(reply.state, Said::Done, "{reply:?}");
        assert_eq!(record(&hub, "merge-1")["after"]["merge_commit"], first);
        assert_eq!(stated(&hub, LANDED).len(), 2);
        Ok(true)
    };
    let done = serving(&lander, act).await?;
    running.stop().await?;
    Ok(done)
}

#[tokio::test]
async fn an_override_keeps_its_answer_when_another_follows() -> Result<()> {
    let mut after = 0;
    while !followed_after(after).await? {
        after += 1;
    }
    Ok(())
}

/// The owner takes the sender out while the override is judged.
#[tokio::test]
async fn an_override_that_is_no_longer_allowed_is_not_pushed() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let landing = fleet.dir.path().join("landing.toml");
    let act = async {
        let judged = async {
            hub.until(|hub| !stated(hub, STATUS).is_empty()).await;
            let text = std::fs::read_to_string(&landing)?;
            std::fs::write(&landing, text.replace("['operator']", "[]"))?;
            Ok::<_, anyhow::Error>(())
        };
        let (reply, changed) = tokio::join!(
            biased;
            fleet.ask("operator", over(&fleet, "merge-1")),
            judged
        );
        changed?;
        reply
    };
    let why = refusal(serving(&lander, act).await?);
    assert!(why.contains("do not name this sender"), "{why}");
    assert!(attempts(&fleet.rig.primary).is_empty());
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    assert!(stated(&hub, LANDED).is_empty());
    running.stop().await?;
    Ok(())
}

/// The landing settings without the repository.
const WITHOUT: &str = "[landing]\noverriders=['operator']\n[github.gate.other]\ntier3_paths=[]\n";

/// The owner takes the repository out of the landing settings.
fn removed(fleet: &Fleet) -> Result<()> {
    Ok(std::fs::write(
        fleet.dir.path().join("landing.toml"),
        WITHOUT,
    )?)
}

/// While the override makes its fence, which has its first question for the identity alone.
#[tokio::test]
async fn an_override_moves_no_mark_once_the_repository_left_the_settings() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let mark = fleet.on(MARK).await?;
    settings_at_identity(&fleet, 1, WITHOUT)?;
    let ask = fleet.ask("operator", over(&fleet, "merge-1"));
    let why = refusal(serving(&lander, ask).await?);
    assert!(why.contains("no landing settings"), "{why}");
    assert_eq!(fleet.on(MARK).await?, mark);
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    assert!(!saved(&hub) && stated(&hub, LANDED).is_empty());
    running.stop().await?;
    Ok(())
}

/// While the override is judged, or between the save of its attempt and the push.
#[tokio::test]
async fn an_override_of_a_repository_that_left_the_settings_is_not_pushed() -> Result<()> {
    for attempted in [false, true] {
        let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        let mark = fleet.on(MARK).await?;
        let judging = (!attempted).then(|| hub.gate(&format!("get:{}", adaptor::key(34))));
        let act = async {
            let taken_out = async {
                match &judging {
                    Some(judging) => judging.reached().await,
                    None => hub.until(saved).await,
                }
                let taken_out = removed(&fleet);
                if let Some(judging) = &judging {
                    judging.open();
                }
                taken_out
            };
            let (reply, taken_out) = tokio::join!(
                biased;
                fleet.ask("operator", over(&fleet, "merge-1")),
                taken_out
            );
            taken_out?;
            reply
        };
        let why = refusal(serving(&lander, act).await?);
        assert!(why.contains("no landing settings"), "{why}");
        assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
        assert_eq!(saved(&hub), attempted);
        // The attempt has its own mark, and none is taken after it.
        let mark = match attempted {
            true => {
                let attempt = attempt_of(&hub);
                assert_eq!(attempt["state"], "Missed");
                attempt["mark"].as_str().unwrap().to_owned()
            }
            false => mark,
        };
        assert_eq!(fleet.on(MARK).await?, mark);
        assert!(stated(&hub, LANDED).is_empty());
        running.stop().await?;
    }
    Ok(())
}

/// This write of the public queue fails, and the owner takes the repository out before the
/// kit asks again. `false`: how the override ended was not saved by then.
async fn removed_after(after: usize) -> Result<bool> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let (lander, mut running) = fleet.start(fleet.site()).await?;
    hub.cut(QUEUE, after);
    let act = async {
        let ask = fleet.ask("operator", over(&fleet, "merge-1"));
        tokio::pin!(ask);
        tokio::select! {
            biased;
            reply = &mut ask => panic!("no write failed after the end was saved: {reply:?}"),
            _ = running.wait(|s| !s.deferred.is_empty()) => {}
        }
        if !saved(&hub) || attempt_of(&hub)["state"] != "Finished" {
            return Ok(false);
        }
        removed(&fleet)?;
        fleet.clock.advance(seconds(RETRY));
        let reply = ask.await?;
        assert_eq!(reply.state, Said::Done, "{reply:?}");
        let main = fleet.on(MAIN).await?;
        assert_eq!(record(&hub, "merge-1")["after"]["merge_commit"], main);
        assert_eq!(stated(&hub, LANDED).len(), 1);
        Ok(true)
    };
    let done = serving(&lander, act).await?;
    running.stop().await?;
    Ok(done)
}

#[tokio::test]
async fn an_override_keeps_its_answer_when_the_repository_leaves_the_settings() -> Result<()> {
    let mut after = 0;
    while !removed_after(after).await? {
        after += 1;
    }
    Ok(())
}

/// The hub does not answer a read of the judgement. The front takes other requests
/// meanwhile, and the head lands.
#[tokio::test]
async fn an_override_lands_what_cannot_be_judged_in_time() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let (lander, mut running) = fleet.start(fleet.site()).await?;
    fleet.figures("override_wait_seconds=2\noverride_judge_seconds=40")?;
    let judging = hub.gate(&format!("get:{}", adaptor::key(34)));
    let act = async {
        let ask = fleet.ask("operator", over(&fleet, "merge-1"));
        let held = async {
            judging.reached().await;
            fleet.clock.advance(seconds(2));
            running.wait(|s| !s.deferred.is_empty()).await;
            health(&fleet).await?;
            let reply = fleet.ask("coordinator", fleet.landing()).await?;
            assert_eq!(reply.state, Said::Accepted, "{reply:?}");
            dropped(&fleet, "land-34", "drop-34").await?;
            assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
            // The judgement is over, and the kit asks again.
            fleet.clock.advance(seconds(40));
            Ok::<_, anyhow::Error>(())
        };
        let (reply, held) = tokio::join!(ask, held);
        held?;
        reply
    };
    let reply = serving(&lander, act).await?;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    let events = stated(&hub, LANDED);
    assert_eq!(events.len(), 1);
    let unmet = events[0].body["override"]["unmet"].to_string();
    assert!(unmet.contains("not judged in time"), "{unmet}");
    assert_eq!(attempts(&fleet.rig.primary).len(), 1);
    running.stop().await?;
    Ok(())
}

/// The judgement is done, and the hub does not answer the last look at the risk document.
#[tokio::test]
async fn an_override_waits_no_longer_for_a_minimum_tier_than_for_its_judgement() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    fleet.adaptor.on_result(|doc| {
        doc["read"]["subjects"][1]["labels"]["names"] = json!(["risk:sensitive"]);
    });
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, mut running) = fleet.start(fleet.site()).await?;
    fleet.figures("override_wait_seconds=2\noverride_judge_seconds=40")?;
    let tail = fleet.hub("lander").events_tail().await?.seq;
    hub.until(|hub| {
        let mut saved = hub.writes().into_iter();
        saved.any(|w| w.name == "doc.lander.evidence" && w.value["through"].as_u64() >= Some(tail))
    })
    .await;
    let act = async {
        let mut ask = std::pin::pin!(fleet.ask("operator", over(&fleet, "merge-1")));
        // The issues, the labels, and then the document that was judged.
        let reads = std::cell::Cell::new(0);
        let point = format!("get:{}", adaptor::key(34));
        let _held = queue_renew::held_at(&hub, ask.as_mut(), &point, |_| {
            reads.set(reads.get() + 1);
            reads.get() == 3
        })
        .await;
        let late = async {
            fleet.clock.advance(seconds(2));
            running.wait(|s| !s.deferred.is_empty()).await;
            // The judgement is over, and the kit asks again.
            fleet.clock.advance(seconds(40));
        };
        tokio::join!(ask, late).0
    };
    let reply = serving(&lander, act).await?;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    let unmet = stated(&hub, LANDED)[0].body["override"]["unmet"].to_string();
    assert!(unmet.contains("PR tier 2 below minimum 3"), "{unmet}");
    let status = stated(&hub, STATUS).pop().unwrap();
    assert!(status.body.get("minimum_tier").is_none());
    running.stop().await?;
    Ok(())
}

/// The front no longer waits when the lander loses the hub. The kit's next round lands it.
#[tokio::test]
async fn an_override_that_ended_late_with_not_yet_is_tried_at_the_next_round() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let (lander, mut running) = fleet.start(fleet.site()).await?;
    let judging = hub.gate(&format!("get:{}", adaptor::key(34)));
    let act = async {
        let ask = fleet.ask("operator", over(&fleet, "merge-1"));
        let held = async {
            judging.reached().await;
            fleet.clock.advance(seconds(5));
            running.wait(|s| !s.deferred.is_empty()).await;
            hub.cut(KEY, 0);
            judging.open();
            // Overrides are served one at a time: the first is over when this one is.
            let other = over_of("merge-2", 34, &fleet.rig.staged.main);
            let why = refusal(fleet.ask("operator", other).await?);
            assert!(why.contains("the pull request head moved to"), "{why}");
            assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
            fleet.clock.advance(seconds(RETRY));
            Ok::<_, anyhow::Error>(())
        };
        let (reply, held) = tokio::join!(ask, held);
        held?;
        reply
    };
    let reply = serving(&lander, act).await?;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    assert_eq!(running.status().deferred, ["merge-1"]);
    assert_eq!(stated(&hub, LANDED).len(), 1);
    running.stop().await?;
    Ok(())
}

/// The front waits for another override for longer than an answer is kept.
#[tokio::test]
async fn a_late_refusal_is_given_after_the_wait_for_another_override() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    fleet.figures(
        "lease_seconds=600\noverride_wait_seconds=61\noverride_late_seconds=60\n\
         override_judge_seconds=300",
    )?;
    let (lander, mut running) = fleet.start(fleet.site()).await?;
    let (ws, s) = (&fleet.rig.primary, &fleet.rig.staged);
    let point = async |to: &str| {
        for name in [SOURCE, "refs/pull/34/head"] {
            ws.run_checked(&["update-ref", name, to], None, None)
                .await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let other = [("a", "1\n"), ("b", "other\n"), ("tests.toml", TESTS)];
    let other = unit_commit(ws, &[&s.main], "demo", &other).await?;
    let first = hub.gate(&format!("get:{KEY}"));
    let second = hub.gate(&format!("get:{}", adaptor::key(34)));
    let act = async {
        let ask = fleet.ask("operator", over(&fleet, "merge-1"));
        tokio::pin!(ask);
        tokio::select! {
            biased;
            reply = &mut ask => panic!("ended before its journal was read: {reply:?}"),
            () = first.reached() => {}
        }
        fleet.clock.advance(seconds(61));
        running.wait(|s| !s.deferred.is_empty()).await;
        point(&other).await?;
        let next = fleet.ask("operator", over_of("merge-2", 34, &other));
        tokio::pin!(next);
        first.open();
        // Overrides are served one at a time: the first is refused by then.
        tokio::select! {
            biased;
            reply = &mut next => panic!("ended before it was judged: {reply:?}"),
            () = second.reached() => {}
        }
        // Tried again, the first would land.
        point(&s.head).await?;
        fleet.clock.advance(seconds(61));
        running.wait(|s| s.deferred.len() > 1).await;
        second.open();
        let why = refusal(ask.await?);
        assert!(why.contains("the pull request head moved to"), "{why}");
        Ok(())
    };
    serving(&lander, act).await?;
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn an_override_of_a_change_that_crosses_units_names_each() -> Result<()> {
    let rows = "[github.gate.demo.units.demo]\nverdicts=['linux-x86_64']\n\
                [github.gate.demo.units.next]\nverdicts=['linux-x86_64','macos-arm64']\n";
    let files = ["units/demo/b", "units/next/unit.toml"];
    let rig = change("demo", Some("units/demo/unit.toml"), &files).await?;
    let (fleet, hub) = set_up(rig, rows, Work::Silent).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let ask = fleet.ask("operator", over(&fleet, "merge-1"));
    let reply = serving(&lander, ask).await?;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    let events = stated(&hub, LANDED);
    assert_eq!(events.len(), 1);
    let units = json!([
        {"unit":"demo","platforms":["linux-x86_64"]},
        {"unit":"next","platforms":["linux-x86_64","macos-arm64"]}
    ]);
    assert_eq!(events[0].body["units"], units);
    let unmet = events[0].body["override"]["unmet"].to_string();
    assert!(unmet.contains("the change crosses units"), "{unmet}");
    running.stop().await?;
    Ok(())
}
#[tokio::test]
async fn override_merge_tries_controls_how_many_attempts_are_made() -> Result<()> {
    for (tries, lands) in [(1, false), (2, true)] {
        let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
        fleet.figures(&format!("override_merge_tries={tries}"))?;
        let hooks = fleet.rig.primary.path().join("hooks");
        let refused = "hgl-refused {\"nonce\":\"NONCE\",\"reason\":\"main moved\"}\n";
        std::fs::write(hooks.join("refuse"), refused)?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        let ask = fleet.ask("operator", over(&fleet, "merge-1"));
        let reply = serving(&lander, ask).await?;
        if lands {
            assert_eq!(reply.state, Said::Done, "{reply:?}");
            assert_eq!(stated(&hub, LANDED).len(), 1);
            assert_eq!(attempts(&fleet.rig.primary).len(), 2);
        } else {
            let why = refusal(reply);
            assert!(why.contains("main moved"), "{why}");
            assert!(stated(&hub, LANDED).is_empty());
            assert_eq!(attempts(&fleet.rig.primary).len(), 1);
        }
        running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn lowering_override_merge_tries_during_the_first_push_stops_retries() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    fleet.figures("override_merge_tries=3")?;
    let hooks = fleet.rig.primary.path().join("hooks");
    let refused = "hgl-refused {\"nonce\":\"NONCE\",\"reason\":\"main moved\"}\n";
    std::fs::write(hooks.join("refuse"), refused)?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let act = async {
        let lower = async {
            loop {
                let written = hub.gate(&format!("wrote:{KEY}"));
                written.reached().await;
                let done = saved(&hub);
                if done {
                    fleet.figures("override_merge_tries=1")?;
                }
                written.open();
                if done {
                    return Ok::<_, anyhow::Error>(());
                }
            }
        };
        let (reply, lowered) = tokio::join!(
            biased;
            fleet.ask("operator", over(&fleet, "merge-1")),
            lower
        );
        lowered?;
        reply
    };
    let why = refusal(serving(&lander, act).await?);
    assert!(why.contains("main moved"), "{why}");
    assert!(stated(&hub, LANDED).is_empty());
    assert_eq!(attempts(&fleet.rig.primary).len(), 1);
    running.stop().await?;
    Ok(())
}

/// hgl-ai#5255: the lander's copy has the task that Forge named first. The one it names now is
/// on EVT alone, as the copy cannot be saved.
#[tokio::test]
async fn an_override_states_the_task_that_forge_names_now() -> Result<()> {
    let (mut fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    whole_unit(&mut fleet).await?;
    let facts = fleet.facts().await?;
    let named = facts.iter().find(|m| m.env.kind == "evt.forge.pr");
    let mut early = named.unwrap().clone();
    early.env.id = "early".into();
    early.env.about.as_mut().unwrap().issue = Some(13);
    fleet.publish(&[early]).await?;
    let (lander, mut running) = fleet.start(fleet.site()).await?;
    running
        .wait(|s| s.handled.iter().any(|(_, id, _)| id == "early"))
        .await;
    for _ in 0..20 {
        hub.cut(EVIDENCE, 0);
    }
    fleet.publish(&facts).await?;
    let ask = fleet.ask("operator", over(&fleet, "merge-1"));
    let reply = serving(&lander, ask).await?;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    let events = stated(&hub, LANDED);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].env.about.as_ref().unwrap().issue, Some(12));
    running.stop().await?;
    Ok(())
}

/// hgl-ai#5255: EVT is made again after the override began. Its task is not known then, and the
/// next start takes it up.
#[tokio::test]
async fn an_override_is_not_pushed_once_evt_was_made_again() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let (lander, mut running) = fleet.start(fleet.site()).await?;
    // It takes the lease before it stages the merge.
    let lease = hub.gate(&format!("create:{KEY}"));
    let act = async {
        let ask = fleet.ask("operator", over(&fleet, "merge-1"));
        let later = async {
            lease.reached().await;
            hub.remake_stream("EVT");
            lease.open();
            running.wait(|s| s.deferred.len() == 1).await;
        };
        tokio::select! {
            biased;
            reply = ask => anyhow::bail!("{reply:?}"),
            () = later => Ok(()),
        }
    };
    serving(&lander, act).await?;
    assert!(!saved(&hub) && stated(&hub, LANDED).is_empty());
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    running.stop().await?;
    Ok(())
}
