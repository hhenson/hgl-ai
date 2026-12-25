//! A part of EVT is gone for good (#3257): what lands past it, and what waits.
use super::*;

/// When the change's one writing turn began, and what else there was.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Turn {
    After,
    /// Its start is in the copy, before the range.
    Before,
    /// Its start is lost, and its end came after the range.
    Within,
    /// The change is from after the range. A control seat's turn on its task is
    /// in the range and left no commit.
    ControlWithin,
    /// From after the range, but the bridge's documents were made again.
    SeatsMadeAgain,
}

const CONTROL: &str = "20261219T070000Z-host-a-controller-demo-12-1-1";

pub(super) fn is_turn(m: &Message) -> bool {
    m.env.kind == "evt.bridge.turn"
}

/// The start of the turn whose end is among the facts.
pub(super) fn start(facts: &[Message]) -> Message {
    let mut m = facts.iter().find(|m| is_turn(m)).unwrap().clone();
    m.env.id = "turn-started".into();
    let body = m.body.as_object_mut().unwrap();
    for k in [
        "ended_at",
        "duration_ms",
        "outcome",
        "trigger",
        "actions",
        "files_changed",
        "end_head",
        "forge_has",
    ] {
        body.remove(k);
    }
    body.insert("phase".into(), json!("started"));
    m
}

fn row(end: &Message) -> Value {
    json!({"id":end.env.id,"body":end.body,"model_ran":true,"published":true})
}

async fn keep_seat(fleet: &Fleet, key: &str, seat: &Value, turns: Value) -> Result<()> {
    let doc = json!({"seat":seat,"repo":"demo","issue":12,"turns":turns,
        "bindings":[{"number":1,"host":"host-a"}]});
    let name = format!("doc.bridge.seat.{key}");
    fleet.hub("bridge.host-a").doc_create(&name, doc).await?;
    Ok(())
}

/// The bridge's document of the change's worker.
pub(super) async fn keep_worker(fleet: &Fleet, facts: &[Message]) -> Result<()> {
    let end = facts.iter().find(|m| is_turn(m)).unwrap();
    let turns = json!([row(end)]);
    keep_seat(fleet, "worker.impl.demo.12", &end.body["seat"], turns).await
}

/// A lander that ran before, missed a range of EVT and starts again.
async fn after_a_range(
    turn: Turn,
) -> Result<(Fleet, MemoryHub, Arc<tokio::sync::Notify>, (u64, u64))> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    // It begins its copy before anything is lost.
    let (lander, running) = fleet.start(fleet.site()).await?;
    running.stop().await?;
    drop(lander);
    let mut facts = fleet.facts().await?;
    let began = start(&facts);
    if turn == Turn::Before {
        fleet.publish(std::slice::from_ref(&began)).await?;
    }
    let mut gone = Vec::new();
    for _ in 0..3 {
        let filler = Draft::new("evt.forge.comment", json!({}));
        gone.push(fleet.hub("forge").publish(filler).await?.place);
    }
    for place in &gone {
        hub.remove(place);
    }
    if turn == Turn::SeatsMadeAgain {
        hub.remake_stream("KV_doc_bridge");
    }
    keep_worker(&fleet, &facts).await?;
    if turn == Turn::ControlWithin {
        let mut end = facts.iter().find(|m| is_turn(m)).unwrap().clone();
        end.env.id = "control-ended".into();
        end.body["id"] = json!(CONTROL);
        end.body["role"] = json!("controller");
        end.body["seat"] = json!({"kind":"topic","name":"controller","repo":"demo","issue":12});
        end.body["end_head"] = end.body["start_head"].clone();
        let seat = end.body["seat"].clone();
        let turns = json!([row(&end)]);
        keep_seat(&fleet, "topic.controller.demo.12", &seat, turns).await?;
    }
    if !matches!(turn, Turn::Before | Turn::Within) {
        let at = facts.iter().position(is_turn).unwrap();
        facts.insert(at, began);
    }
    fleet.publish(&facts).await?;
    let range = (gone[0].seq, gone[2].seq);
    Ok((fleet, hub, idle, range))
}

/// The last status has line 1 missing, with this in its record.
fn waits(hub: &MemoryHub, said: &str) -> bool {
    stated(hub, STATUS).last().is_some_and(|m| {
        let (status, record) = super::row(m, 1);
        status == "missing" && record.contains(said)
    })
}

async fn evidence(fleet: &Fleet) -> Result<Value> {
    let doc = fleet.hub("lander").doc_get(EVIDENCE).await?;
    Ok(doc.unwrap().value)
}

#[tokio::test]
async fn a_change_from_after_a_lost_range_lands_and_the_range_stays_missing() -> Result<()> {
    let (fleet, hub, idle, (a, b)) = after_a_range(Turn::After).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    retried(&fleet, &lander, &hub, &idle, landed).await;
    let shown = health(&fleet).await?;
    let lost = format!("EVT {a} to {b} is lost: a change lands only");
    assert!(shown.contains(&lost), "{shown}");
    assert_eq!(evidence(&fleet).await?["missing"], json!([[a, b]]));
    let merge = stated(&hub, LANDED)[0].body["merge"]["merge_commit"].clone();
    assert_eq!(fleet.on(MAIN).await?, merge);
    running.stop().await?;
    drop(lander);
    // A later start keeps it at its places.
    fleet.clock.advance(seconds(600));
    let (_lander, running) = fleet.start(fleet.site()).await?;
    assert_eq!(evidence(&fleet).await?["missing"], json!([[a, b]]));
    assert!(health(&fleet).await?.contains(&lost));
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_change_that_a_lost_range_can_be_about_waits_and_says_why() -> Result<()> {
    for (turn, why) in [
        (Turn::Before, "20261219T083000Z-host-a-impl-demo-12-1-1"),
        (Turn::Within, "20261219T083000Z-host-a-impl-demo-12-1-1"),
        (Turn::ControlWithin, CONTROL),
        (Turn::SeatsMadeAgain, "seat documents were made again"),
    ] {
        let (fleet, hub, idle, (a, b)) = after_a_range(turn).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        retried(&fleet, &lander, &hub, &idle, |hub| waits(hub, why)).await;
        let range = format!("EVT {a} to {b} is lost");
        assert!(waits(&hub, &range), "{turn:?}");
        for kind in [GATE, REFUSED, LANDED] {
            assert!(stated(&hub, kind).is_empty(), "{turn:?} {kind}");
        }
        assert_eq!(fleet.asks().await?.as_array().unwrap().len(), 1);
        assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
        running.stop().await?;
    }
    Ok(())
}

/// A lander that read these facts, and starts again after EVT was made again.
async fn after_a_remake(
    facts: &[Message],
    fleet: &Fleet,
    hub: &MemoryHub,
) -> Result<(Arc<Lander>, Running)> {
    let (lander, mut running) = fleet.start(fleet.site()).await?;
    fleet.publish(facts).await?;
    running.wait(|s| s.handled.len() >= facts.len()).await;
    running.stop().await?;
    drop(lander);
    let old = evidence(fleet).await?;
    hub.remake_stream("EVT");
    fleet.clock.advance(seconds(600));
    let started = fleet.start(fleet.site()).await?;
    let new = evidence(fleet).await?;
    for k in ["made", "through"] {
        assert_eq!(new["before"][k], old[k]);
    }
    let kept = fleet.hub("lander");
    let kept = kept.doc_keys("doc.lander.evidence.before.").await?;
    assert_eq!(kept.len(), 1);
    Ok(started)
}

#[tokio::test]
async fn a_change_from_before_an_evt_made_again_waits() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    // The bridge's stream is shown to be older than the first event.
    fleet.clock.advance(seconds(1));
    let mut facts = fleet.facts().await?;
    keep_worker(&fleet, &facts).await?;
    let at = facts.iter().position(is_turn).unwrap();
    facts.insert(at, start(&facts));
    let (lander, running) = after_a_remake(&facts, &fleet, &hub).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let turn = "20261219T083000Z-host-a-impl-demo-12-1-1";
    retried(&fleet, &lander, &hub, &idle, |hub| waits(hub, turn)).await;
    assert!(waits(&hub, "all from before EVT was made again"));
    // All but the start comes again. The end alone does not show when it began.
    facts.remove(at);
    fleet.publish(&facts).await?;
    let tail = fleet.hub("lander").events_tail().await?.seq;
    hub.until(|hub| {
        let last = hub.writes().into_iter().rfind(|w| w.name == EVIDENCE);
        last.is_some_and(|w| w.value["through"].as_u64() >= Some(tail))
    })
    .await;
    // A new loop tells where the ask stands once more.
    let seen = stated(&hub, STATUS).len();
    let told = |hub: &MemoryHub| stated(hub, STATUS).len() > seen;
    retried(&fleet, &lander, &hub, &idle, told).await;
    assert!(stated(&hub, GATE).is_empty());
    assert!(waits(&hub, turn));
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_change_from_after_an_evt_made_again_lands() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    // The bridge's stream is shown to be older than the first event.
    fleet.clock.advance(seconds(1));
    let other = Draft::new("evt.forge.comment", json!({}));
    let place = fleet.hub("forge").publish(other).await?.place;
    let other = fleet.hub("forge").read_at(&place).await?.unwrap();
    let (lander, running) = after_a_remake(&[other], &fleet, &hub).await?;
    let facts = fleet.facts().await?;
    let at = facts.iter().position(is_turn).unwrap();
    fleet.publish(&facts[..at]).await?;
    // The visit is taken anew, and a review counts only after it.
    let saw = |hub: &MemoryHub| {
        let last = hub.writes().into_iter().rfind(|w| w.name == VISITS);
        last.is_some_and(|w| w.value["seen"]["34"]["told"] != json!(u64::MAX))
    };
    retried(&fleet, &lander, &hub, &idle, saw).await;
    keep_worker(&fleet, &facts).await?;
    fleet.publish(&[start(&facts)]).await?;
    fleet.publish(&facts[at..]).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    retried(&fleet, &lander, &hub, &idle, landed).await;
    assert_eq!(stated(&hub, LANDED).len(), 1);
    assert!(health(&fleet).await?.contains("a change lands only"));
    running.stop().await?;
    Ok(())
}

/// #3384: the place of the drop is one of the EVT that is gone.
#[tokio::test]
async fn a_dropped_head_comes_back_by_a_push_in_an_evt_made_again() -> Result<()> {
    let (fleet, hub, _) = Fleet::watched(Work::Silent).await?;
    let facts = fleet.facts().await?;
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet
        .ask("operator", fleet.landing().id("console-1"))
        .await?;
    dropped(&fleet, "console-1", "drop-1").await?;
    running.stop().await?;
    drop(lander);
    hub.remake_stream("EVT");
    fleet.clock.advance(seconds(3600));
    let (_lander, running) = fleet.start(fleet.site()).await?;
    let ask = async |id: &str| fleet.ask("coordinator", fleet.landing().id(id)).await;
    assert_eq!(ask("late-1").await?.state, Said::Refused);
    for (n, head) in [
        (1001, &fleet.rig.staged.main),
        (1002, &fleet.rig.staged.head),
    ] {
        let about = About {
            head: Some(head.clone()),
            ..fleet.landing().about.unwrap()
        };
        let body = json!({"kind":"pull-request-synchronized","push":n});
        let event = Draft::new("evt.forge.pr", body).id(format!("push-{n}"));
        fleet.hub("forge").publish(event.about(about)).await?;
    }
    let reply = ask("land-again").await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    running.stop().await?;
    Ok(())
}

async fn set_aside(fleet: &Fleet, way: &str, message: &str) -> Result<Reply> {
    let body = json!({"way":way,"item":{"id":message},"reason":"a test"});
    let request = Draft::new("req.lander.override", body).id(format!("{way}-1"));
    fleet.ask("operator", request).await
}

#[tokio::test]
async fn a_message_set_aside_before_evt_was_made_again_takes_no_place_in_it() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let forge = fleet.hub("forge");
    let comment = || Draft::new("evt.forge.comment", json!({}));
    for _ in 0..20 {
        forge.publish(comment()).await?;
    }
    let (lander, mut running) = fleet.start(fleet.site()).await?;
    let tail = fleet.hub("lander").events_tail().await?.seq;
    let read = |s: &hgl_ai_kit::Status| s.handled.iter().any(|(at, ..)| at.seq == tail);
    running.wait(read).await;
    // Neither try of it can be saved.
    for _ in 0..2 {
        hub.cut(EVIDENCE, 0);
    }
    let place = forge.publish(comment().id("aside-1")).await?.place.seq;
    let stuck = running.wait(|s| s.stuck.is_some()).await.stuck;
    assert_eq!(stuck.unwrap().0, "aside-1");
    let reply = set_aside(&fleet, "skip", "aside-1").await?;
    assert_eq!(reply.state, Said::Done, "{reply:?}");
    running.stop().await?;
    drop(lander);

    hub.remake_stream("EVT");
    fleet.clock.advance(seconds(600));
    let (_lander, running) = fleet.start(fleet.site()).await?;
    let reply = set_aside(&fleet, "unskip", "aside-1").await?;
    assert_eq!(reply.state, Said::Refused, "{reply:?}");
    let why = reply.reason.unwrap();
    assert!(why.contains("not shown to be of the EVT"), "{why}");
    let copy = evidence(&fleet).await?;
    assert!(copy["through"].as_u64().unwrap() < place, "{copy}");
    // The new EVT's own event at that place is taken, as is each before it.
    let count = place + 2;
    for _ in 0..count {
        forge.publish(comment()).await?;
    }
    hub.until(|hub| {
        let last = hub.writes().into_iter().rfind(|w| w.name == EVIDENCE);
        last.is_some_and(|w| w.value["facts"] == count)
    })
    .await;
    let copy = evidence(&fleet).await?;
    assert!(copy["through"].as_u64().unwrap() > place, "{copy}");
    assert_eq!(copy["missing"], json!([]));
    running.stop().await?;
    Ok(())
}

/// Until it is saved, a range lost meanwhile is never got past.
#[tokio::test]
async fn the_time_of_the_seat_documents_is_saved_later_if_a_start_cannot_read_it() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    hub.cut("stream:KV_doc_bridge", 0);
    let (lander, running) = fleet.start(fleet.site()).await?;
    assert!(evidence(&fleet).await?.get("seats").is_none());
    until(&lander, &hub, |hub| {
        let last = hub.writes().into_iter().rfind(|w| w.name == EVIDENCE);
        last.is_some_and(|w| w.value["seats"].is_object())
    })
    .await;
    running.stop().await?;
    Ok(())
}
