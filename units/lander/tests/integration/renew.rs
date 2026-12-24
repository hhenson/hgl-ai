//! The forge's `renew` gives the repository another identity (#4297).
use super::*;

/// As `renew N` does: the refs stay, and the receiver has a new identity.
fn renew(fleet: &Fleet) -> Result<String> {
    let id = hgl_ai_kit::hub::new_id();
    std::fs::write(fleet.rig.primary.path().join("hooks/id"), &id)?;
    Ok(id)
}

/// The journal's last saved attempt.
fn attempt_of(hub: &MemoryHub) -> Value {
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
async fn left_open(fleet: &Fleet, hub: &MemoryHub, pushed: bool) -> Result<()> {
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let stop = async {
        hub.until(saved).await;
        while pushed {
            // The first lease refresh after the push.
            let refresh = hub.gate(&format!("put:{KEY}"));
            refresh.reached().await;
            if fleet.on(MAIN).await? != fleet.rig.staged.main {
                break;
            }
            refresh.open();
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

/// Drop the one entry, with the attempt and the receiver where both are given.
async fn drop_as(fleet: &Fleet, id: &str, renewed: Option<(&str, &str)>) -> Result<Reply> {
    let entry = fleet.asks().await?[0].clone();
    let mut item = json!({"repo":"demo","pr":34,"head":entry["head"],
        "at":entry["revision"],"id":entry["request"]});
    if let Some((attempt, receiver)) = renewed {
        item["attempt"] = json!(attempt);
        item["receiver"] = json!(receiver);
    }
    let body = json!({"way":"drop","item":item,"reason":"renewed"});
    let request = Draft::new("req.lander.override", body).id(id);
    fleet.ask("operator", request).await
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
        let command = format!("--attempt {nonce} --receiver {renewed} --reason TEXT");
        let told = |hub: &MemoryHub| {
            let last = stated(hub, STATUS).pop();
            last.is_some_and(|m| row(&m, 1).1.contains(&command))
        };
        let act = async {
            hub.until(told).await;
            let last = stated(&hub, STATUS).pop().unwrap();
            assert_eq!(row(&last, 1).0, "missing");
            let summary = last.body["summary"].as_str().unwrap();
            assert!(summary.contains("not bound to this primary"), "{summary}");
            // The second is as where the forge's address leads to a copy.
            for (id, attempt, receiver, why) in [
                ("no-1", "other", &*renewed, "no such attempt"),
                ("no-2", nonce, "other", "does not have that receiver"),
                ("no-3", nonce, old, "names that receiver already"),
            ] {
                let reply = drop_as(&fleet, id, Some((attempt, receiver))).await?;
                assert_eq!(reply.state, Said::Refused, "{reply:?}");
                let reason = reply.reason.unwrap();
                assert!(reason.contains(why), "{reason}");
            }
            // A drop alone does not say that this is no copy.
            assert_eq!(drop_as(&fleet, "plain", None).await?.state, Said::Done);
            assert_eq!(attempt_of(&hub), open);
            assert_eq!(fleet.asks().await?[0]["under_way"], true);
            assert_eq!(fleet.on(MARK).await?, mark);
            assert!(stated(&hub, LANDED).is_empty());

            let reply = drop_as(&fleet, "settle", Some((nonce, &renewed))).await?;
            assert_eq!(reply.state, Said::Done, "{reply:?}");
            hub.until(emptied).await;
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            biased;
            done = act => done?,
            ended = lander.work() => panic!("{ended:?}"),
        }
        // Git alone says what became of it.
        let over = attempt_of(&hub);
        assert_eq!(over["state"], if pushed { "Finished" } else { "Missed" });
        assert_eq!(over["nonce"], nonce);
        assert_eq!(over["primary"], renewed);
        assert_eq!(stated(&hub, LANDED).len(), usize::from(pushed));
        assert_eq!(fleet.on(MAIN).await?, main);
        let records = stated(&hub, "evt.lander.override");
        let record = records.iter().find(|m| m.body["request"] == "settle");
        let record = &record.unwrap().body;
        assert_eq!(record["item"]["attempt"], nonce);
        assert_eq!(record["item"]["receiver"], renewed);
        assert_eq!(record["reason"], "renewed");
        running.stop().await?;
    }
    Ok(())
}
