//! The forge's `renew` gives the repository another identity (#4297).
use super::*;

/// As `renew N` does: the refs stay, and the receiver has a new identity.
pub(super) fn renew(fleet: &Fleet) -> Result<String> {
    let id = hgl_ai_kit::hub::new_id();
    std::fs::write(fleet.rig.primary.path().join("hooks/id"), &id)?;
    Ok(id)
}

/// The journal's last saved attempt.
pub(super) fn attempt_of(hub: &MemoryHub) -> Value {
    let last = hub.writes().into_iter().rfind(|w| w.name == KEY).unwrap();
    last.value["attempt"].clone()
}

fn finished(hub: &MemoryHub) -> bool {
    landed(hub) && attempt_of(hub)["state"] == "Finished"
}

/// A backup from before the landing comes back on both hosts.
async fn restore(fleet: &Fleet) -> Result<()> {
    let (rig, main) = (&fleet.rig, fleet.rig.staged.main.as_str());
    let staged = "refs/landing/34";
    for (ws, args) in [
        (&*rig.primary, ["update-ref", MAIN, main]),
        (&rig._mirror, ["update-ref", MAIN, main]),
        // It can be gone already.
        (&rig._mirror, ["update-ref", staged, main]),
        (&rig._mirror, ["update-ref", "-d", staged]),
    ] {
        ws.run_checked(&args, None, None).await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_landing_after_a_renewal_names_the_new_identity() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    retried(&fleet, &lander, &hub, &idle, finished).await;
    running.stop().await?;
    drop(lander);
    let first = attempt_of(&hub);
    assert_eq!(first["primary"], fleet.rig.receiver);

    restore(&fleet).await?;
    let renewed = renew(&fleet)?;
    // The second merge is another commit, as its time is another.
    fleet.clock.advance(seconds(600));
    let (lander, running) = fleet.start(fleet.site()).await?;
    let again = fleet.landing().id("land-again");
    let reply = fleet.ask("coordinator", again).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    let twice = |hub: &MemoryHub| stated(hub, LANDED).len() == 2 && finished(hub);
    retried(&fleet, &lander, &hub, &idle, twice).await;
    let second = attempt_of(&hub);
    assert_eq!(second["primary"], renewed);
    assert_ne!(second["nonce"], first["nonce"]);
    assert_eq!(fleet.on(MAIN).await?, second["staged"]["merge"]);
    let all = attempts(&fleet.rig.primary);
    assert_eq!(all.last().unwrap()["receiver"], renewed);
    running.stop().await?;
    Ok(())
}

/// The lander stops with the attempt saved: before its push, or after it.
pub(super) async fn left_open(fleet: &Fleet, hub: &MemoryHub, pushed: bool) -> Result<()> {
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let stop = async {
        hub.until(saved).await;
        if pushed {
            loop {
                // The first lease refresh after the push.
                let refresh = hub.gate(&format!("put:{KEY}"));
                refresh.reached().await;
                if fleet.on(MAIN).await? != fleet.rig.staged.main {
                    break;
                }
                refresh.open();
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = stop => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));
    Ok(())
}

/// Set aside the attempt as the journal has it, but for these words.
pub(super) async fn aside(
    fleet: &Fleet,
    id: &str,
    attempt: &Value,
    words: &[(&str, &str)],
) -> Result<Reply> {
    let ask = &attempt["ask"];
    let now = std::fs::read_to_string(fleet.rig.primary.path().join("hooks/id"))?;
    let mut item = json!({"repo":"demo","pr":34,"head":ask["head"],
        "at":ask["revision"],"id":ask["request"],"attempt":attempt["nonce"],
        "was":attempt["primary"],"receiver":now});
    for (name, word) in words {
        item[*name] = json!(word);
    }
    let body = json!({"way":"set-aside","item":item,"reason":"renewed"});
    let request = Draft::new("req.lander.override", body).id(id).v(2);
    fleet.ask("operator", request).await
}

/// The refusal's reason.
pub(super) fn refusal(reply: Reply) -> String {
    assert_eq!(reply.state, Said::Refused, "{reply:?}");
    reply.reason.unwrap()
}

/// Line 1 of the newest status.
fn first_line(hub: &MemoryHub) -> String {
    let last = stated(hub, STATUS).pop();
    last.map_or(String::new(), |m| row(&m, 1).1.to_owned())
}

/// Whether the newest status of each of these pull requests says so in line 1.
fn all_say(hub: &MemoryHub, prs: &[u64], what: &str) -> bool {
    let said = stated(hub, STATUS);
    let last = |pr: &u64| said.iter().rfind(|m| m.body["pr"] == *pr);
    prs.iter()
        .all(|pr| last(pr).is_some_and(|m| row(m, 1).1.contains(what)))
}

/// Pull request 35 of task 13: its head, with the files of 34, and its facts.
pub(super) async fn second_change(fleet: &Fleet) -> Result<(String, Vec<Message>)> {
    let (ws, s) = (&fleet.rig.primary, &fleet.rig.staged);
    let who = CommitIdentity {
        name: "test".into(),
        email: "test@example.invalid".into(),
    };
    let tree = ws.tree_of(&s.head).await?;
    let head = ws
        .commit_tree(&tree, &[&s.main], "second", &who, Time::UNIX_EPOCH)
        .await?;
    ws.run_checked(&["update-ref", "refs/pull/35/head", &head], None, None)
        .await?;
    let facts = for_35(&fleet.facts().await?, &s.head, &head);
    Ok((head, facts))
}

pub(super) async fn ask_35(fleet: &Fleet, head: &str) -> Result<()> {
    let mut ask = fleet.landing_of("land-35", 35, head);
    ask.about.as_mut().unwrap().issue = Some(13);
    let reply = fleet.ask("coordinator", ask).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    Ok(())
}

/// The landing settings become `text` while the lander waits for the answer to its `nth`
/// question for the forge's identity from now on.
pub(super) fn settings_at_identity(fleet: &Fleet, nth: usize, text: &str) -> Result<()> {
    let hooks = fleet.rig.primary.path().join("hooks");
    std::fs::write(hooks.join("landing.new"), text)?;
    let landing = fleet.dir.path().join("landing.toml");
    let run = format!(
        "echo >>\"$here/identities\"\n\
         if [ \"$(wc -l <\"$here/identities\")\" -eq {nth} ]; then\n\
         cp \"$here/landing.new\" '{}'\nfi\n",
        landing.display()
    );
    Ok(std::fs::write(hooks.join("on-identity"), run)?)
}

/// The record of this override.
pub(super) fn record(hub: &MemoryHub, id: &str) -> Value {
    let records = stated(hub, "evt.lander.override");
    let of = |m: &&Message| m.body["request"] == id;
    records.iter().find(of).unwrap().body.clone()
}

#[tokio::test]
async fn an_attempt_from_before_a_renewal_waits_for_the_operator() -> Result<()> {
    for pushed in [false, true] {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        left_open(&fleet, &hub, pushed).await?;
        let main = fleet.on(MAIN).await?;
        assert_eq!(main != fleet.rig.staged.main, pushed);
        let open = attempt_of(&hub);
        assert_eq!(open["state"], "Dispatched");
        let nonce = open["nonce"].as_str().unwrap();
        let old = fleet.rig.receiver.as_str();
        let renewed = renew(&fleet)?;
        let mark = fleet.on(MARK).await?;

        let (lander, running) = fleet.start(fleet.site()).await?;
        let ask = &open["ask"];
        let command = format!(
            "hgl-ai land override set-aside demo#34 {} --at {} --ask-id land-34 \
             --attempt {nonce} --was {old} --receiver {renewed} --reason TEXT",
            ask["head"].as_str().unwrap(),
            ask["revision"]
        );
        let act = async {
            hub.until(|hub| first_line(hub).contains(&command)).await;
            let last = stated(&hub, STATUS).pop().unwrap();
            assert_eq!(row(&last, 1).0, "missing");
            let summary = last.body["summary"].as_str().unwrap();
            assert!(summary.contains("not bound to this primary"), "{summary}");
            let shows = match pushed {
                true => "main holds the landing",
                false => "main does not hold the landing",
            };
            // The third is as where the forge's address leads to a copy.
            for (id, words, why) in [
                (
                    "no-1",
                    &[("attempt", "other")][..],
                    "not the one that was named",
                ),
                (
                    "no-2",
                    &[("was", "other")][..],
                    "not the one that was named",
                ),
                (
                    "no-3",
                    &[("receiver", "other")][..],
                    "does not have that receiver",
                ),
                ("no-4", &[][..], shows),
            ] {
                let reason = refusal(aside(&fleet, id, &open, words).await?);
                assert!(reason.contains(why), "{reason}");
                assert_eq!(record(&hub, id)["outcome"], "refused");
            }
            // A drop alone does not say that this is no copy.
            let item = json!({"repo":"demo","pr":34,"head":ask["head"],
                "at":ask["revision"],"id":ask["request"]});
            // One that has a word of `set-aside` is not taken for a plain one.
            for (v, name, word) in [
                (1, "attempt", nonce),
                (1, "outcome", "missed"),
                (2, "attempt", nonce),
                (2, "was", old),
                (2, "receiver", renewed.as_str()),
                (2, "outcome", "missed"),
            ] {
                let mut item = item.clone();
                item[name] = json!(word);
                let body = json!({"way":"drop","item":item,"reason":"stuck"});
                let id = format!("mixed-{v}-{name}");
                let mixed = Draft::new("req.lander.override", body).id(&id).v(v);
                let reason = refusal(fleet.ask("operator", mixed).await?);
                // The contract's v2 itself refuses the attempt.
                let why = match (v, name) {
                    (2, "attempt") => "invalid override request",
                    _ => "the way set-aside does",
                };
                assert!(reason.contains(why), "{id}: {reason}");
                assert_eq!(attempt_of(&hub), open);
                assert_eq!(fleet.asks().await?[0]["under_way"], true);
            }
            let plain = json!({"way":"drop","item":item,"reason":"stuck"});
            let plain = Draft::new("req.lander.override", plain).id("plain");
            assert_eq!(fleet.ask("operator", plain).await?.state, Said::Done);
            assert_eq!(attempt_of(&hub), open);
            assert_eq!(fleet.asks().await?[0]["under_way"], true);
            assert_eq!(fleet.on(MARK).await?, mark);
            assert!(stated(&hub, LANDED).is_empty());

            if !pushed {
                let landed = [("outcome", "landed")];
                let reason = refusal(aside(&fleet, "no-5", &open, &landed).await?);
                assert!(reason.contains("cannot be stated"), "{reason}");
                assert_eq!(attempt_of(&hub), open);
            }
            let outcome = if pushed { "landed" } else { "missed" };
            let words = [("outcome", outcome)];
            let reply = aside(&fleet, "aside", &open, &words).await?;
            assert_eq!(reply.state, Said::Done, "{reply:?}");
            hub.until(emptied).await;
            assert_eq!(stated(&hub, LANDED).len(), usize::from(pushed));
            assert_eq!(fleet.on(MAIN).await?, main);
            if !pushed {
                assert_eq!(attempt_of(&hub), Value::Null);
                let next = fleet.landing().id("next");
                let reply = fleet.ask("owner", next).await?;
                assert_eq!(reply.state, Said::Accepted, "{reply:?}");
            }
            hub.until(finished).await;
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            biased;
            done = act => done?,
            ended = lander.work() => panic!("{ended:?}"),
        }
        let last = attempt_of(&hub);
        assert_eq!(last["primary"], renewed);
        assert_eq!(last["nonce"] == nonce, pushed);
        assert_eq!(stated(&hub, LANDED).len(), 1);
        assert_eq!(fleet.on(MAIN).await?, last["staged"]["merge"]);
        let said = record(&hub, "aside");
        assert_eq!(said["way"], "set-aside");
        for (name, word) in [
            ("attempt", nonce),
            ("was", old),
            ("receiver", renewed.as_str()),
        ] {
            assert_eq!(said["item"][name], word);
        }
        assert_eq!(
            (&said["by"], &said["reason"]),
            (&json!("operator"), &json!("renewed"))
        );
        assert_eq!(said["before"]["request"], "land-34");
        let set_aside = &said["after"];
        assert_eq!(set_aside["attempt"], nonce);
        assert_eq!(set_aside["was"], old);
        assert_eq!(set_aside["receiver"], renewed);
        assert_eq!(
            set_aside["outcome"],
            if pushed { "landed" } else { "missed" }
        );
        running.stop().await?;
    }
    Ok(())
}

/// The operator's word stands in for the accepted mark of a single, also where
/// the new primary has that mark.
#[tokio::test]
async fn a_scoped_single_is_set_aside_with_and_without_its_mark() -> Result<()> {
    use super::repository::{ONLY, change, set_up};
    for inherited in [true, false] {
        let rig = change("", None, &["src/b"]).await?;
        let (fleet, hub) = set_up(rig, ONLY, Work::Pass).await?;
        fleet.scoped()?;
        left_open(&fleet, &hub, true).await?;
        let open = attempt_of(&hub);
        assert_eq!(open["state"], "Dispatched");
        assert_eq!(open["scoped"]["v"], 6);
        let main = fleet.on(MAIN).await?;
        let renewed = renew(&fleet)?;
        if !inherited {
            let gone = ["update-ref", "-d", MARK];
            fleet.rig.primary.run_checked(&gone, None, None).await?;
        }
        let (lander, running) = fleet.start(fleet.site()).await?;
        let command = format!("--attempt {}", open["nonce"].as_str().unwrap());
        let act = async {
            hub.until(|hub| first_line(hub).contains(&command)).await;
            let words = [("outcome", "landed")];
            let reply = aside(&fleet, "aside", &open, &words).await?;
            assert_eq!(reply.state, Said::Done, "{reply:?}");
            hub.until(finished).await;
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            biased;
            done = act => done?,
            ended = lander.work() => panic!("{ended:?}"),
        }
        let last = attempt_of(&hub);
        assert_eq!(last["primary"], renewed);
        assert!(last.get("scoped").is_none());
        assert_eq!(fleet.on(MAIN).await?, main);
        let landed = stated(&hub, LANDED);
        assert_eq!(landed.len(), 1);
        assert_eq!(landed[0].env.about.as_ref().unwrap().issue, Some(12));
        running.stop().await?;
    }
    Ok(())
}

/// The backup has not the mark of the last attempt, and nobody ran `renew`.
#[tokio::test]
async fn an_attempt_that_is_over_and_blocks_is_set_aside() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, finished).await;
    running.stop().await?;
    drop(lander);
    let over = attempt_of(&hub);

    restore(&fleet).await?;
    let gone = ["update-ref", "-d", MARK];
    fleet.rig.primary.run_checked(&gone, None, None).await?;
    fleet.clock.advance(seconds(600));
    let (lander, running) = fleet.start(fleet.site()).await?;
    let (head, facts) = second_change(&fleet).await?;
    fleet.publish(&facts).await?;
    fleet
        .ask("coordinator", fleet.landing().id("land-again"))
        .await?;
    ask_35(&fleet, &head).await?;
    let command = format!("--attempt {}", over["nonce"].as_str().unwrap());
    let act = async {
        // Also the ask that found the mark of the round used up.
        hub.until(|hub| all_say(hub, &[34, 35], &command)).await;
        assert_eq!(stated(&hub, LANDED).len(), 1);
        let missed = [("outcome", "missed")];
        let reason = refusal(aside(&fleet, "no-1", &over, &missed).await?);
        assert!(reason.contains("takes no outcome"), "{reason}");
        let reply = aside(&fleet, "aside", &over, &[]).await?;
        assert_eq!(reply.state, Said::Done, "{reply:?}");
        // The ask that waited lands by itself.
        hub.until(|hub| stated(hub, LANDED).len() == 2).await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    let landed = stated(&hub, LANDED).pop().unwrap();
    assert_eq!(landed.env.about.unwrap().pr, Some(34));
    assert_eq!(record(&hub, "aside")["after"]["state"], "Finished");
    running.stop().await?;
    Ok(())
}

/// The lander stops between its own write and the kit's record of the override.
#[tokio::test]
async fn a_repeated_override_records_all_that_was_set_aside() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    left_open(&fleet, &hub, false).await?;
    let open = attempt_of(&hub);
    let renewed = renew(&fleet)?;
    // No loop runs, so the only writes are those of the override.
    let (_lander, mut running) = fleet.start(fleet.site()).await?;
    // The public queue is written with the lease, and again after the save.
    hub.cut(QUEUE, 1);
    let words = [("outcome", "missed")];
    let (reply, ()) = tokio::join!(aside(&fleet, "aside", &open, &words), async {
        // Put off, and the kit asks again.
        running.wait(|s| s.deferred.len() == 1).await;
        assert_eq!(attempt_of(&hub), Value::Null);
        fleet.clock.advance(seconds(RETRY));
    });
    assert_eq!(reply?.state, Said::Done);
    let said = record(&hub, "aside");
    let expected = json!({"attempt":open["nonce"],"was":open["primary"],"receiver":renewed,
        "merge":open["staged"]["merge"],"state":"Dispatched","main":"main does not hold",
        "outcome":"missed"});
    assert_eq!(said["after"], expected);
    running.stop().await?;
    Ok(())
}

/// The owner sets `followed` while a `set-aside` waits: for the lease, or for the kit's
/// next request after a write that failed. Only one that is saved by then is done.
#[tokio::test]
async fn a_set_aside_that_waits_does_nothing_once_the_repository_is_followed() -> Result<()> {
    for (cut, done) in [
        // The lease is not taken.
        (Some((KEY, 0)), false),
        // The public queue is written with the lease, and again after the save.
        (Some((QUEUE, 1)), true),
        (None, false),
    ] {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        left_open(&fleet, &hub, false).await?;
        let open = attempt_of(&hub);
        renew(&fleet)?;
        let mark = fleet.on(MARK).await?;
        let (_lander, mut running) = fleet.start(fleet.site()).await?;
        let words = [("outcome", "missed")];
        let ask = aside(&fleet, "aside", &open, &words);
        let follow = || super::follow::settings(&fleet, "followed=true");
        let (reply, changed) = if let Some((name, after)) = cut {
            hub.cut(name, after);
            tokio::join!(ask, async {
                running.wait(|s| s.deferred.len() == 1).await;
                let changed = follow();
                fleet.clock.advance(seconds(RETRY));
                changed
            })
        } else {
            let lease = hub.gate(&format!("get:{KEY}"));
            tokio::join!(ask, async {
                lease.reached().await;
                let changed = follow();
                lease.open();
                changed
            })
        };
        changed?;
        let reply = reply?;
        if done {
            assert_eq!(reply.state, Said::Done, "{reply:?}");
            let after = &record(&hub, "aside")["after"];
            assert_eq!(after["attempt"], open["nonce"]);
            assert_eq!(attempt_of(&hub), Value::Null);
        } else {
            let why = refusal(reply);
            assert!(why.contains("another lander"), "{cut:?}: {why}");
            assert_eq!(fleet.on(MARK).await?, mark, "{cut:?}");
            assert_eq!(attempt_of(&hub), open, "{cut:?}");
        }
        running.stop().await?;
    }
    Ok(())
}

/// `followed` is set while the `set-aside` makes its fence: its second question for the
/// forge's identity is the one for the mark.
#[tokio::test]
async fn a_set_aside_moves_no_mark_once_the_repository_is_followed() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    left_open(&fleet, &hub, false).await?;
    let open = attempt_of(&hub);
    renew(&fleet)?;
    let mark = fleet.on(MARK).await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    let followed = "[landing]\noverriders=['operator']\n[github.gate.demo]\nfollowed=true\n";
    settings_at_identity(&fleet, 2, followed)?;
    let why = refusal(aside(&fleet, "aside", &open, &[("outcome", "missed")]).await?);
    assert!(why.contains("another lander"), "{why}");
    assert_eq!(fleet.on(MARK).await?, mark);
    assert_eq!(attempt_of(&hub), open);
    running.stop().await?;
    Ok(())
}

/// Hold the second call at `point`, or with `later` the next read of the journal after it,
/// and set `followed` meanwhile. The override `id` is refused and not saved.
async fn followed_at(
    fleet: &Fleet,
    hub: &MemoryHub,
    (point, later): (&str, bool),
    id: &str,
    ask: impl Future<Output = Result<Reply>>,
) -> Result<()> {
    let calls = [(); 2].map(|()| hub.gate(point));
    calls[0].open();
    let (reply, changed) = tokio::join!(ask, async {
        calls[1].reached().await;
        let mut held = calls[1].clone();
        if later {
            held = hub.gate(&format!("get:{KEY}"));
            calls[1].open();
            held.reached().await;
        }
        let changed = super::follow::settings(fleet, "followed=true");
        held.open();
        changed
    });
    changed?;
    let why = refusal(reply?);
    assert!(why.contains("another lander"), "{point} {later}: {why}");
    let last = hub.writes().into_iter().rfind(|w| w.name == KEY).unwrap();
    let drops = last.value["drops"].as_array().cloned();
    let saved = drops.is_some_and(|all| all.iter().any(|d| d["by"] == id));
    assert!(!saved, "{point} {later}");
    Ok(())
}

/// The settings change at the last call of the hub before the save, or while that confirms
/// the lease.
#[tokio::test]
async fn a_set_aside_or_a_drop_is_not_saved_once_the_repository_is_followed() -> Result<()> {
    for later in [false, true] {
        followed_before_the_save(later).await?;
    }
    Ok(())
}

async fn followed_before_the_save(later: bool) -> Result<()> {
    // An attempt that is over takes no outcome, and moves no mark.
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, finished).await;
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));
    let over = attempt_of(&hub);
    let (_lander, running) = fleet.start(fleet.site()).await?;
    // The lease is taken, and then refreshed after `main` was read.
    let ask = aside(&fleet, "aside", &over, &[]);
    let point = format!("put:{KEY}");
    followed_at(&fleet, &hub, (point.as_str(), later), "aside", ask).await?;
    assert_eq!(attempt_of(&hub), over);
    running.stop().await?;

    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    let reply = fleet.ask("coordinator", fleet.landing()).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    let asks = fleet.asks().await?;
    let item = json!({"repo":"demo","pr":34,"head":fleet.rig.staged.head,
        "at":1,"id":"land-34"});
    let body = json!({"way":"drop","item":item,"reason":"stuck"});
    let request = Draft::new("req.lander.override", body).id("drop-34");
    // An earlier drop by this request is looked for twice.
    let ask = fleet.ask("operator", request);
    let point = "get:doc.lander.dropped.demo.drop-34";
    followed_at(&fleet, &hub, (point, later), "drop-34", ask).await?;
    assert_eq!(asks.as_array().unwrap().len(), 1);
    assert_eq!(fleet.asks().await?, asks);
    running.stop().await?;
    Ok(())
}

/// #4321: a refusal that cannot be stated hid why every ask waits.
#[tokio::test]
async fn a_refusal_that_cannot_be_stated_hides_no_other_stall() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let id = hgl_ai_lander::standing::refused_id("land-34");
    let (head, facts) = second_change(&fleet).await?;
    // The event that blocks 34 has the id of its refusal.
    let mut blocked = fleet.facts().await?;
    *blocked.last_mut().unwrap() = threads(&blocked, &id, 2);
    fleet.publish(&blocked).await?;
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    ask_35(&fleet, &head).await?;
    until(&lander, &hub, saved).await;
    running.stop().await?;
    drop(lander);
    let s = &fleet.rig.staged;
    let command = format!(
        "land override drop demo#34 {} --at 1 --ask-id land-34",
        s.head
    );
    let said = stated(&hub, STATUS);
    let shown = said.iter().find(|m| row(m, 1).1.contains(&command));
    // It is over, and still first of two.
    let shown = shown.unwrap();
    assert_eq!(shown.body["queue"], json!({"place":1,"of":2}));
    assert!(
        !row(shown, 8).1.contains("override merge"),
        "{}",
        shown.body
    );
    assert!(stated(&hub, REFUSED).is_empty());
    let open = attempt_of(&hub);
    assert_eq!(open["ask"]["pr"], 35);
    let nonce = open["nonce"].as_str().unwrap();

    renew(&fleet)?;
    fleet.clock.advance(seconds(600));
    let (lander, running) = fleet.start(fleet.site()).await?;
    let act = async {
        let aside_35 = format!("--attempt {nonce}");
        hub.until(|hub| all_say(hub, &[34, 35], &aside_35)).await;
        let mut item = json!({"repo":"demo","pr":35,"head":head,"was":open["primary"],
            "at":open["ask"]["revision"],"id":"land-35","attempt":nonce,"outcome":"missed"});
        let now = std::fs::read_to_string(fleet.rig.primary.path().join("hooks/id"))?;
        item["receiver"] = json!(now);
        let body = json!({"way":"set-aside","item":item,"reason":"renewed"});
        let request = Draft::new("req.lander.override", body).id("aside").v(2);
        let reply = fleet.ask("operator", request).await?;
        assert_eq!(reply.state, Said::Done, "{reply:?}");
        // The command that line 1 of 34 had.
        dropped(&fleet, "land-34", "drop-34").await?;
        assert_eq!(record(&hub, "drop-34")["outcome"], "done");
        let mut again = fleet.landing_of("land-35-b", 35, &head);
        again.about.as_mut().unwrap().issue = Some(13);
        let reply = fleet.ask("owner", again).await?;
        assert_eq!(reply.state, Said::Accepted, "{reply:?}");
        hub.until(landed).await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert!(stated(&hub, REFUSED).is_empty());
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_head_pushed_while_an_attempt_waits_keeps_its_review() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    left_open(&fleet, &hub, false).await?;
    // The fleet begins with a visit of 35, which is not pushed yet here.
    let visits = fleet.hub("lander");
    let mut doc = visits.doc_get(VISITS).await?.unwrap();
    doc.value["seen"].as_object_mut().unwrap().remove("35");
    visits.doc_update(VISITS, doc.value, doc.revision).await?;
    let open = attempt_of(&hub);
    renew(&fleet)?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let act = async {
        hub.until(|hub| all_say(hub, &[34], "not bound to this primary"))
            .await;
        let (head, facts) = second_change(&fleet).await?;
        let turn = |m: &Message| m.env.kind == "evt.bridge.turn";
        let work = facts.iter().position(turn).unwrap();
        fleet.publish(&facts[..work]).await?;
        let seen = |hub: &MemoryHub| {
            let last = hub.writes().into_iter().rfind(|w| w.name == VISITS);
            last.is_some_and(|w| w.value["seen"]["35"].is_object())
        };
        hub.until(seen).await;
        // The turn and the review come during the wait too.
        fleet.publish(&facts[work..]).await?;
        assert_eq!(attempt_of(&hub), open);
        let reply = aside(&fleet, "aside", &open, &[("outcome", "missed")]).await?;
        assert_eq!(reply.state, Said::Done, "{reply:?}");
        ask_35(&fleet, &head).await?;
        hub.until(landed).await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    let landed = stated(&hub, LANDED).pop().unwrap();
    assert_eq!(landed.env.about.unwrap().pr, Some(35));
    running.stop().await?;
    Ok(())
}
