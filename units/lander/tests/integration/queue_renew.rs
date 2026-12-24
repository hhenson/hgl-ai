//! The operator's `queue-renew` (hgl-ai#4581): from a dispatch document that cannot be read
//! to the work going on.
use super::ahead::{Run, THREE, asked};
use super::merge::{over, serving};
use super::renew::{attempt_of, left_open, record, refusal};
use super::skip::shown;
use super::unread::spoil;
use super::*;
use hgl_ai_kit::LockRecord;

const COPY: &str = "doc.lander.renewal.demo.renew-1";

fn receiver(fleet: &Fleet) -> Result<String> {
    let id = fleet.rig.primary.path().join("hooks/id");
    Ok(std::fs::read_to_string(id)?)
}

async fn renewal_by(fleet: &Fleet, id: &str, at: u64, receiver: &str) -> Result<Reply> {
    let item = json!({"repo":"demo","at":at,"receiver":receiver});
    let body = json!({"way":"queue-renew","item":item,"reason":"it cannot be read"});
    let request = Draft::new("req.lander.override", body).id(id).v(3);
    fleet.ask("operator", request).await
}

async fn renewal(fleet: &Fleet, at: u64) -> Result<Reply> {
    renewal_by(fleet, "renew-1", at, &receiver(fleet)?).await
}

/// The reply, and how often the kit had to ask again. Each of its waits is over at once.
async fn answered(fleet: &Fleet, running: &mut Running, at: u64) -> Result<(Reply, usize)> {
    let ask = renewal(fleet, at);
    tokio::pin!(ask);
    for tries in 1..=9 {
        tokio::select! {
            biased;
            reply = &mut ask => return Ok((reply?, tries - 1)),
            _ = running.wait(move |s| s.deferred.len() >= tries) => {}
        }
        fleet.clock.advance(seconds(RETRY));
    }
    anyhow::bail!("no answer")
}

/// Change the saved document, whose lease is over. Its revision, and its value.
async fn edit(fleet: &Fleet, change: impl FnOnce(&mut Value)) -> Result<(u64, Value)> {
    let own = fleet.hub("lander");
    let mut value = own.doc_get(KEY).await?.unwrap().value;
    value.as_object_mut().unwrap().remove("_lease");
    change(&mut value);
    spoil(fleet, KEY, &value).await?;
    let revision = own.doc_get(KEY).await?.unwrap().revision;
    Ok((revision.0, value))
}

fn done(reply: Reply) {
    assert_eq!(reply.state, Said::Done, "{reply:?}");
}

/// What the override's record says that it set aside.
fn set_aside(hub: &MemoryHub) -> String {
    record(hub, "renew-1")["set_aside"].to_string()
}

/// The requests that were refused.
fn refused(hub: &MemoryHub) -> Vec<String> {
    let all = stated(hub, REFUSED);
    let request = |m: &Message| m.body["request"].as_str().unwrap().to_owned();
    all.iter().map(request).collect()
}

/// A row of pull request 35 that does not read, as it has no revision.
fn add_bad_row(fleet: &Fleet, value: &mut Value) {
    let row = json!({"repo":"demo","pr":35,"head":fleet.rig.staged.head,"request":"land-35"});
    value["asks"].as_array_mut().unwrap().push(row);
}

#[tokio::test]
async fn one_bad_ask_among_three_is_refused_and_the_others_land() -> Result<()> {
    let run = asked(Work::Pass, THREE, 6).await?;
    let (at, raw) = edit(&run.fleet, |value| {
        assert_eq!(value["asks"][1]["request"], "land-35");
        value["asks"][1]["head"] = json!(7);
    })
    .await?;
    let run = run.restarted().await?;
    let Run {
        fleet, hub, idle, ..
    } = &run;
    let own = fleet.hub("lander");
    let now = receiver(fleet)?;
    let command =
        format!("hgl-ai land override queue-renew demo --at {at} --receiver {now} --reason TEXT");
    let act = async {
        // No look writes, so the command stays right.
        for _ in 0..2 {
            let shown = shown(fleet, idle, &command).await?;
            assert!(shown.contains("part `asks`"), "{shown}");
            assert_eq!(own.doc_get(KEY).await?.unwrap().revision.0, at);
            fleet.clock.advance(seconds(RETRY));
        }
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = run.lander.work() => panic!("{ended:?}"),
    }
    let mark = fleet.on(MARK).await?;
    for (id, at, receiver, why) in [
        (
            "no-1",
            at + 1,
            now.as_str(),
            format!("is at revision {at} now"),
        ),
        ("no-2", at, "other", "does not have that receiver".into()),
    ] {
        let reason = refusal(renewal_by(fleet, id, at, receiver).await?);
        assert!(reason.contains(&why), "{reason}");
    }
    assert_eq!(own.doc_get(KEY).await?.unwrap().revision.0, at);
    assert_eq!(fleet.on(MARK).await?, mark);

    done(renewal(fleet, at).await?);
    assert_eq!(record(hub, "renew-1")["before"], raw);
    assert!(set_aside(hub).contains("land-35"), "{}", set_aside(hub));
    assert_eq!(refused(hub), ["land-35"]);
    let told = stated(hub, REFUSED).remove(0);
    assert_eq!(told.env.about.unwrap().pr, Some(35));
    assert_eq!(
        (&told.body["failure"], &told.body["retry"]),
        (&json!("blocked"), &json!(false))
    );
    let line = told.body["line"].as_str().unwrap();
    assert!(line.contains("ask again"), "{line}");
    let at = own.doc_get(KEY).await?.unwrap().revision.0;
    let reason = refusal(renewal_by(fleet, "no-3", at, &now).await?);
    assert!(reason.contains("the lander can read"), "{reason}");

    run.until(|hub| stated(hub, LANDED).len() == 2 && emptied(hub))
        .await?;
    let landed = stated(hub, LANDED);
    let prs = landed.iter().map(|m| m.env.about.as_ref().unwrap().pr);
    assert!(prs.eq([Some(34), Some(36)]));
    assert_eq!(refused(hub), ["land-35"]);
    run.running.stop().await?;
    Ok(())
}

/// An attempt that cannot be read is settled from git.
#[tokio::test]
async fn a_lost_attempt_is_stated_once_if_it_landed_and_else_its_ask_lands_later() -> Result<()> {
    for pushed in [false, true] {
        let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        left_open(&fleet, &hub, pushed).await?;
        let main = fleet.on(MAIN).await?;
        let revision = attempt_of(&hub)["ask"]["revision"].as_u64().unwrap();
        let (at, _) = edit(&fleet, |value| {
            value["attempt"]["staged"]["tree"] = json!(7);
        })
        .await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        done(renewal(&fleet, at).await?);
        assert_eq!(attempt_of(&hub), Value::Null);
        // Nothing lands by it.
        assert_eq!(fleet.on(MAIN).await?, main);
        assert_eq!(stated(&hub, LANDED).len(), usize::from(pushed));
        let asks = fleet.asks().await?;
        if pushed {
            assert_eq!(asks, json!([]));
            assert!(set_aside(&hub).contains(&main));
            let landed = stated(&hub, LANDED).remove(0);
            assert_eq!(landed.body["mark"], "rules");
            assert_eq!(landed.body["merge"]["merge_commit"], main);
            assert!(landed.body.get("review").is_none());
            assert_eq!(landed.env.about.unwrap().issue, Some(12));
        } else {
            assert_eq!(asks[0]["request"], "land-34");
            assert_eq!(asks[0]["revision"], revision + 1);
            assert!(asks[0].get("under_way").is_none());
        }
        let writes = hub.writes().len();
        let looked = |hub: &MemoryHub| {
            let later = hub.writes().split_off(writes);
            landed(hub) && later.iter().any(|w| w.name == KEY)
        };
        retried(&fleet, &lander, &hub, &idle, looked).await;
        let landed = stated(&hub, LANDED);
        assert_eq!(landed.len(), 1);
        let merge = &landed[0].body["merge"]["merge_commit"];
        assert_eq!(fleet.on(MAIN).await?, *merge);
        assert!(refused(&hub).is_empty());
        running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn an_attempt_that_reads_stays_beside_a_bad_ask() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    left_open(&fleet, &hub, true).await?;
    let open = attempt_of(&hub);
    let (at, _) = edit(&fleet, |value| add_bad_row(&fleet, value)).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    done(renewal(&fleet, at).await?);
    assert_eq!(attempt_of(&hub), open);
    assert!(stated(&hub, LANDED).is_empty());
    assert_eq!(refused(&hub), ["land-35"]);
    retried(&fleet, &lander, &hub, &idle, landed).await;
    // With the review that it was judged on.
    let landed = stated(&hub, LANDED);
    assert_eq!(landed.len(), 1);
    assert!(landed[0].body["review"].is_object());
    assert_eq!(refused(&hub), ["land-35"]);
    running.stop().await?;
    Ok(())
}

/// The drop waits for the push to be settled, and then the document is lost: the attempt,
/// or the drop itself.
#[tokio::test]
async fn an_ask_whose_drop_was_pending_does_not_come_back() -> Result<()> {
    for lost_attempt in [true, false] {
        let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        left_open(&fleet, &hub, false).await?;
        let main = fleet.on(MAIN).await?;
        let (at, _) = edit(&fleet, |value| {
            if lost_attempt {
                value["dropping"] = value["asks"][0].clone();
                value["attempt"]["mark"] = json!(7);
            } else {
                value["dropping"] = json!(7);
            }
        })
        .await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        done(renewal(&fleet, at).await?);
        assert_eq!(attempt_of(&hub).is_null(), lost_attempt);
        retried(&fleet, &lander, &hub, &idle, emptied).await;
        assert_eq!(fleet.on(MAIN).await?, main);
        assert!(stated(&hub, LANDED).is_empty());
        // The operator's own record tells of the drop.
        assert!(refused(&hub).is_empty());
        running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_document_of_the_wrong_shape_is_an_empty_queue_and_each_ask_is_refused() -> Result<()> {
    for shape in [json!("text"), json!([7]), json!({"asks":{}})] {
        let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        fleet.publish(&fleet.facts().await?).await?;
        let (first, running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        running.stop().await?;
        drop(first);
        fleet.clock.advance(seconds(600));
        spoil(&fleet, KEY, &shape).await?;
        let at = fleet.hub("lander").doc_get(KEY).await?.unwrap().revision;

        let (lander, running) = fleet.start(fleet.site()).await?;
        done(renewal(&fleet, at.0).await?);
        assert_eq!(record(&hub, "renew-1")["before"], shape);
        // The public queue names it.
        assert_eq!(refused(&hub), ["land-34"]);
        assert_eq!(fleet.asks().await?, json!([]));
        let again = fleet.landing().id("land-again");
        let reply = fleet.ask("coordinator", again).await?;
        assert_eq!(reply.state, Said::Accepted, "{reply:?}");
        retried(&fleet, &lander, &hub, &idle, landed).await;
        assert_eq!(stated(&hub, LANDED).len(), 1);
        running.stop().await?;
    }
    Ok(())
}

/// The first is no lease. The second is in force, and the renewal waits for its end.
#[tokio::test]
async fn a_lease_that_cannot_be_read_goes_and_one_in_force_is_waited_for() -> Result<()> {
    for in_force in [false, true] {
        let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        fleet.publish(&fleet.facts().await?).await?;
        let (first, running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        running.stop().await?;
        drop(first);
        fleet.clock.advance(seconds(600));
        let now = fleet.clock.now();
        let lease = LockRecord {
            holder: "other".into(),
            acquired_at: now,
            token: "t".into(),
            until: now + seconds(RETRY + 1),
        };
        let (at, _) = edit(&fleet, |value| {
            if in_force {
                value["_lease"] = json!(lease);
                value["fences"] = json!(7);
            } else {
                value["_lease"] = json!(7);
            }
        })
        .await?;
        let (lander, mut running) = fleet.start(fleet.site()).await?;
        let (reply, waited) = answered(&fleet, &mut running, at).await?;
        done(reply);
        assert_eq!(waited, if in_force { 2 } else { 0 });
        assert_eq!(fleet.asks().await?[0]["request"], "land-34");
        assert!(refused(&hub).is_empty());
        retried(&fleet, &lander, &hub, &idle, landed).await;
        running.stop().await?;
    }
    Ok(())
}

/// This write fails, and nothing follows it until the kit asks again. `false`: there was no
/// such write.
async fn renewed_despite(point: &str, after: usize) -> Result<bool> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    left_open(&fleet, &hub, true).await?;
    let main = fleet.on(MAIN).await?;
    let (at, raw) = edit(&fleet, |value| {
        value["attempt"]["nonce"] = json!(7);
        add_bad_row(&fleet, value);
    })
    .await?;
    let (_lander, mut running) = fleet.start(fleet.site()).await?;
    hub.cut(point, after);
    let (reply, waited) = answered(&fleet, &mut running, at).await?;
    done(reply);
    assert_eq!(record(&hub, "renew-1")["before"], raw);
    let said = set_aside(&hub);
    assert!(said.contains("land-35") && said.contains(&main), "{said}");
    assert_eq!(refused(&hub), ["land-35"], "{point} {after}");
    let landed = stated(&hub, LANDED);
    assert_eq!(landed.len(), 1, "{point} {after}");
    assert_eq!(landed[0].body["merge"]["merge_commit"], main);
    assert_eq!(attempt_of(&hub), Value::Null);
    assert_eq!(fleet.asks().await?, json!([]));
    running.stop().await?;
    Ok(waited > 0)
}

#[tokio::test]
async fn a_renewal_that_stops_at_any_write_is_done_once() -> Result<()> {
    for point in [COPY, KEY, LANDED, REFUSED, QUEUE] {
        let mut after = 0;
        while renewed_despite(point, after).await? {
            after += 1;
        }
        assert!(after > 0, "{point}");
    }
    Ok(())
}

/// The landing of an override could not be stated, and then its attempt cannot be read. The
/// override itself is still to be answered.
#[tokio::test]
async fn a_lost_attempt_of_an_override_is_stated_with_what_was_saved_of_it() -> Result<()> {
    for whole in [true, false] {
        let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
        let (lander, mut running) = fleet.start(fleet.site()).await?;
        hub.cut(LANDED, 0);
        let act = async {
            let ask = fleet.ask("operator", over(&fleet, "merge-1"));
            tokio::pin!(ask);
            tokio::select! {
                biased;
                reply = &mut ask => panic!("answered before it was settled: {reply:?}"),
                _ = running.wait(|s| !s.deferred.is_empty()) => {}
            }
            let (at, _) = edit(&fleet, |value| {
                assert_eq!(value["attempt"]["state"], "Landed");
                value["attempt"]["mark"] = json!(7);
                if !whole {
                    value["attempt"]["over"]["unmet"] = json!(7);
                }
            })
            .await?;
            done(renewal(&fleet, at).await?);
            fleet.clock.advance(seconds(RETRY));
            ask.await
        };
        done(serving(&lander, act).await?);
        let main = fleet.on(MAIN).await?;
        assert_eq!(record(&hub, "merge-1")["after"]["merge_commit"], main);
        let landed = stated(&hub, LANDED);
        assert_eq!(landed.len(), 1);
        let body = &landed[0].body;
        assert_eq!(body["merge"]["merge_commit"], main);
        if whole {
            assert_eq!(body["mark"], "override");
            assert_eq!(body["override"]["request"], "merge-1");
        } else {
            assert_eq!(body["mark"], "owner");
        }
        running.stop().await?;
    }
    Ok(())
}
