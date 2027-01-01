//! The operator's `queue-renew` (hgl-ai#4581): from a dispatch document that cannot be read
//! to the work going on.
use super::ahead::{Run, THREE, asked};
use super::merge::{over, serving};
use super::renew::{aside, ask_35, attempt_of, left_open, record, refusal, second_change};
use super::skip::shown;
use super::unread::{rebuilt, spoil};
use super::*;
use futures::StreamExt;
use hgl_ai_kit::{
    LockRecord,
    hub::{memory::Gate, nats::MAX_MESSAGE_BYTES},
    way,
};
use hgl_ai_lander::journal::{Record, UnreadDrop};
use serde::Deserialize;
use std::pin::Pin;

pub(super) mod owed;

const COPY: &str = "doc.lander.renewal.demo.renew-1";
const PLAN: &str = "doc.lander.renewal.demo.renew-1.plan";
/// Of the ask of 34: that it was refused, and that this is still to be stated.
const LOST: &str = "doc.lander.lost.demo.land-34";
const OWED: &str = "doc.lander.owed.demo.land-34";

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

pub(super) async fn renewal(fleet: &Fleet, at: u64) -> Result<Reply> {
    renewal_by(fleet, "renew-1", at, &receiver(fleet)?).await
}

/// The reply, and how often the kit had to ask again. Each of its waits is over at once.
async fn reply_of(
    fleet: &Fleet,
    running: &mut Running,
    mut ask: Pin<&mut impl Future<Output = Result<Reply>>>,
) -> Result<(Reply, usize)> {
    for tries in 1..=9 {
        tokio::select! {
            biased;
            reply = ask.as_mut() => return Ok((reply?, tries - 1)),
            _ = running.wait(move |s| s.deferred.len() >= tries) => {}
        }
        fleet.clock.advance(seconds(RETRY));
    }
    anyhow::bail!("no answer")
}

pub(super) async fn answered(
    fleet: &Fleet,
    running: &mut Running,
    at: u64,
) -> Result<(Reply, usize)> {
    let ask = renewal(fleet, at);
    tokio::pin!(ask);
    reply_of(fleet, running, ask).await
}

/// Put these asks in the public queue, as where its last write is still owed.
async fn owe_public(fleet: &Fleet, asks: Value) -> Result<()> {
    spoil(fleet, QUEUE, &json!({"repo":"demo","asks":asks})).await
}

/// A lander took the ask of 34 and stopped.
async fn left_queued(fleet: &Fleet) -> Result<()> {
    let facts = fleet.facts().await?;
    fleet.publish(&facts).await?;
    let (lander, mut running) = fleet.start(fleet.site()).await?;
    running.wait(|s| s.handled.len() >= facts.len()).await;
    let reply = fleet.ask("coordinator", fleet.landing()).await?;
    assert_eq!(reply.state, Said::Accepted, "{reply:?}");
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));
    Ok(())
}

/// Change the saved document, whose lease is over. Its revision, and its value.
pub(super) async fn edit(fleet: &Fleet, change: impl FnOnce(&mut Value)) -> Result<(u64, Value)> {
    let own = fleet.hub("lander");
    let mut value = own.doc_get(KEY).await?.unwrap().value;
    value.as_object_mut().unwrap().remove("_lease");
    change(&mut value);
    spoil(fleet, KEY, &value).await?;
    let revision = own.doc_get(KEY).await?.unwrap().revision;
    Ok((revision.0, value))
}

pub(super) fn done(reply: Reply) {
    assert_eq!(reply.state, Said::Done, "{reply:?}");
}

/// What the override's record says that it set aside.
pub(super) fn set_aside(hub: &MemoryHub) -> String {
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
    // They are independent, so either can be first.
    let prs: std::collections::BTreeSet<_> = prs.collect();
    assert!(prs.into_iter().eq([Some(34), Some(36)]));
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

/// The landing was stated before its attempt was lost. The mark says for which task.
#[tokio::test]
async fn a_stated_scoped_landing_is_settled_only_for_the_task_of_its_mark() -> Result<()> {
    use super::repository::{ONLY, change, set_up};
    for task in [12, 99] {
        let rig = change("", None, &["src/b"]).await?;
        let (fleet, hub) = set_up(rig, ONLY, Work::Pass).await?;
        fleet.scoped()?;
        left_open(&fleet, &hub, true).await?;
        let mut open = attempt_of(&hub);
        assert_eq!(open["scoped"]["land"]["issue"], 12);
        open["state"] = json!("Landed");
        let mut event = Record::deserialize(&open)?.landed()?;
        event.about.as_mut().unwrap().issue = Some(task);
        fleet.hub("lander").publish(event).await?;
        let (at, _) = edit(&fleet, |value| {
            value["attempt"]["staged"]["tree"] = json!(7);
        })
        .await?;
        let (_lander, mut running) = fleet.start(fleet.site()).await?;
        if task == 12 {
            done(renewal(&fleet, at).await?);
            assert_eq!(attempt_of(&hub), Value::Null);
            assert_eq!(fleet.asks().await?, json!([]));
        } else {
            tokio::select! {
                reply = renewal(&fleet, at) => panic!("another task was accepted: {reply:?}"),
                _ = running.wait(|s| s.deferred.iter().any(|id| id == "renew-1")) => {}
            }
            assert!(fleet.hub("lander").doc_get(PLAN).await?.is_none());
        }
        assert_eq!(stated(&hub, LANDED).len(), 1);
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
/// or the drop itself. The saved drop can also be there only as a value that was kept beside
/// its document: that is of another ask ("other", and "legacy" where the renewal itself keeps
/// the row there), or is not JSON.
#[tokio::test]
async fn an_ask_whose_drop_was_pending_does_not_come_back() -> Result<()> {
    const ARCHIVE: &str = "doc.lander.dropped.demo.drop-1";
    for (lost_attempt, kept) in [
        (true, ""),
        (false, ""),
        (true, "other"),
        (false, "other"),
        (true, "not JSON"),
        (false, "not JSON"),
        (true, "legacy"),
    ] {
        let case = format!("{lost_attempt} {kept}");
        let (mut fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        left_open(&fleet, &hub, false).await?;
        let main = fleet.on(MAIN).await?;
        let mut row = Value::Null;
        let (at, _) = edit(&fleet, |value| {
            // The operator's drop is saved in the same write.
            row = json!({"by":"drop-1","ask":value["asks"][0]});
            if lost_attempt {
                value["attempt"]["mark"] = json!(7);
            }
            if lost_attempt && kept.is_empty() {
                value["dropping"] = value["asks"][0].clone();
                return;
            }
            value["dropping"] = json!(7);
            value["drops"] = match kept {
                "" => json!([row]),
                _ => json!(7),
            };
            if kept == "legacy" {
                value["dropped"] = row.clone();
            }
        })
        .await?;
        let own = fleet.hub("lander");
        if kept == "other" || kept == "not JSON" {
            use sha2::{Digest, Sha256};
            let digest = format!("{:x}", Sha256::digest(row.to_string()));
            let copy = format!("doc.lander.unread.dropped.demo.drop-1.{}", &digest[..16]);
            own.doc_create(&copy, row.clone()).await?;
        }
        if kept == "not JSON" {
            owed::garble(&mut fleet, ARCHIVE).await?;
        } else if !kept.is_empty() {
            let mut other = row.clone();
            other["ask"]["pr"] = json!(36);
            own.doc_create(ARCHIVE, other).await?;
        }
        let (lander, running) = fleet.start(fleet.site()).await?;
        done(renewal(&fleet, at).await?);
        assert_eq!(attempt_of(&hub).is_null(), lost_attempt, "{case}");
        retried(&fleet, &lander, &hub, &idle, emptied).await;
        assert_eq!(fleet.on(MAIN).await?, main);
        assert!(stated(&hub, LANDED).is_empty(), "{case}");
        // The operator's own record tells of the drop.
        assert!(refused(&hub).is_empty(), "{case}");
        running.stop().await?;
        drop(lander);
        if kept != "legacy" {
            continue;
        }
        // Only the accepted request still names the ask.
        fleet.clock.advance(seconds(600));
        let (at, _) = edit(&fleet, |value| {
            for part in ["asks", "attempt", "drops"] {
                value[part] = json!(7);
            }
        })
        .await?;
        let (_lander, running) = fleet.start(fleet.site()).await?;
        done(renewal_by(&fleet, "renew-2", at, &receiver(&fleet)?).await?);
        assert!(stated(&hub, LANDED).is_empty(), "{case}");
        assert!(refused(&hub).is_empty(), "{case}");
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

/// An event has no room for it, so the kit keeps it in parts that the record names.
#[tokio::test]
async fn a_document_larger_than_an_event_is_whole_in_the_parts_of_the_record() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    left_queued(&fleet).await?;
    let large = json!("x".repeat(MAX_MESSAGE_BYTES));
    spoil(&fleet, KEY, &large).await?;
    let own = fleet.hub("lander");
    let at = own.doc_get(KEY).await?.unwrap().revision;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    done(renewal(&fleet, at.0).await?);
    let said: way::Record = serde_json::from_value(record(&hub, "renew-1"))?;
    assert!(said.changed.before.is_none() && said.changed.before_parts.is_some());
    let before = said
        .value(own.as_ref(), "lander", way::Side::Before)
        .await?;
    assert!(before.as_ref() == Some(&large));
    assert!(!set_aside(&hub).contains("too large"));
    running.stop().await?;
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

fn writes_of(hub: &MemoryHub, point: &str) -> usize {
    let documents = hub.writes().iter().filter(|w| w.name == point).count();
    documents + stated(hub, point).len()
}

/// This write fails, and nothing follows it until the kit asks again. How many such writes
/// a renewal has.
async fn renewed_despite(point: &str, after: Option<usize>) -> Result<usize> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    left_open(&fleet, &hub, true).await?;
    let main = fleet.on(MAIN).await?;
    let (at, raw) = edit(&fleet, |value| {
        value["attempt"]["nonce"] = json!(7);
        add_bad_row(&fleet, value);
    })
    .await?;
    let (_lander, mut running) = fleet.start(fleet.site()).await?;
    let before = writes_of(&hub, point);
    if let Some(after) = after {
        hub.cut(point, after);
    }
    let (reply, _) = answered(&fleet, &mut running, at).await?;
    done(reply);
    let writes = writes_of(&hub, point) - before;
    assert_eq!(record(&hub, "renew-1")["before"], raw);
    let said = set_aside(&hub);
    assert!(said.contains("land-35") && said.contains(&main), "{said}");
    assert_eq!(refused(&hub), ["land-35"], "{point} {after:?}");
    let landed = stated(&hub, LANDED);
    assert_eq!(landed.len(), 1, "{point} {after:?}");
    assert_eq!(landed[0].body["merge"]["merge_commit"], main);
    assert_eq!(attempt_of(&hub), Value::Null);
    assert_eq!(fleet.asks().await?, json!([]));
    running.stop().await?;
    Ok(writes)
}

#[tokio::test]
async fn a_renewal_of_which_any_write_fails_is_done_once() -> Result<()> {
    for point in [COPY, KEY, PLAN, LANDED, REFUSED, QUEUE] {
        let writes = renewed_despite(point, None).await?;
        assert!(writes > 0, "{point}");
        for after in 0..writes {
            renewed_despite(point, Some(after)).await?;
        }
    }
    Ok(())
}

/// Hold the hub at `point` once `when` holds there. What asks has not ended by then, and goes
/// on once the gate that this gives is opened.
pub(super) async fn held_at(
    hub: &MemoryHub,
    mut ask: Pin<&mut impl Future<Output: std::fmt::Debug>>,
    point: &str,
    when: impl Fn(&MemoryHub) -> bool,
) -> Gate {
    let mut gate = hub.gate(point);
    loop {
        tokio::select! {
            biased;
            reply = ask.as_mut() => panic!("ended before {point}: {reply:?}"),
            () = gate.reached() => {}
        }
        if when(hub) {
            return gate;
        }
        let next = hub.gate(point);
        gate.open();
        gate = next;
    }
}

/// End the lander where it stands, its lease in force, and start another one. The hub gives
/// the override's request again.
async fn restarted(
    fleet: &Fleet,
    hub: &MemoryHub,
    lander: Arc<Lander>,
    running: Running,
) -> Result<(Arc<Lander>, Running)> {
    let ended = running.stop_unless(async {}).await;
    assert!(ended.is_none(), "{ended:?}");
    drop(lander);
    let next = fleet.start(fleet.site()).await?;
    let is_request = |m: Message| m.env.id == "renew-1" && m.env.kind == "req.lander.override";
    let all = hub.stored();
    let request = all.iter().find(|s| s.decode().is_ok_and(is_request));
    hub.redeliver(&request.unwrap().place);
    Ok(next)
}

pub(super) fn last_of(hub: &MemoryHub, name: &str) -> Value {
    let last = hub.writes().into_iter().rfind(|w| w.name == name);
    last.map_or(Value::Null, |w| w.value)
}

/// Whether the new queue is saved.
fn is_renewed(hub: &MemoryHub) -> bool {
    last_of(hub, KEY)["renewed"].is_object()
}

/// The lander is gone after each step that it has written: the copy, the lease, the mark, the
/// plan, the landing, the refusal, the queue and its public view. Nothing that is left of the
/// attempt names the landing.
#[tokio::test]
async fn a_renewal_goes_on_in_the_next_lander_wherever_the_last_one_was() -> Result<()> {
    type When = fn(&MemoryHub) -> bool;
    let [put, wrote, view] = [
        format!("put:{KEY}"),
        format!("wrote:{KEY}"),
        format!("wrote:{QUEUE}"),
    ];
    let cases: [(&str, &str, When); 8] = [
        ("", put.as_str(), |hub| writes_of(hub, COPY) > 0),
        ("", wrote.as_str(), |hub| {
            last_of(hub, KEY)["_lease"].is_object()
        }),
        (PLAN, put.as_str(), |hub| {
            let queue = format!("{COPY}.queue-");
            hub.writes().iter().any(|w| w.name.starts_with(&queue))
        }),
        (LANDED, put.as_str(), |hub| writes_of(hub, PLAN) > 0),
        (REFUSED, put.as_str(), |hub| writes_of(hub, LANDED) > 0),
        ("", put.as_str(), |hub| writes_of(hub, REFUSED) > 0),
        ("", wrote.as_str(), is_renewed),
        ("", view.as_str(), is_renewed),
    ];
    for (n, (cut, point, when)) in cases.into_iter().enumerate() {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        left_open(&fleet, &hub, true).await?;
        let main = fleet.on(MAIN).await?;
        let head = fleet.rig.staged.head.clone();
        let fence_key = format!("doc.lander.fence.demo.34.12.{head}");
        let fence = json!({"pr":34,"task":12,"head":head,"after":1});
        let own = fleet.hub("lander");
        let made = own.doc_create(&fence_key, fence.clone()).await?;
        let (at, raw) = edit(&fleet, |value| {
            value["attempt"] = json!(7);
            let row = value["asks"][0].as_object_mut().unwrap();
            row.remove("under_way");
            add_bad_row(&fleet, value);
        })
        .await?;
        let mark = fleet.on(MARK).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        if !cut.is_empty() {
            hub.cut(cut, 0);
        }
        let ask = renewal(&fleet, at);
        tokio::pin!(ask);
        held_at(&hub, ask.as_mut(), point, when).await;
        assert_eq!(fleet.on(MARK).await? != mark, n > 1, "{n}");
        let (lander, mut running) = restarted(&fleet, &hub, lander, running).await?;
        // A drop that comes after the plan is no matter of this landing.
        let later = cut == LANDED;
        if later {
            own.doc_update(&fence_key, fence, made).await?;
        }
        let (reply, _) = reply_of(&fleet, &mut running, ask).await?;
        done(reply);
        assert_eq!(record(&hub, "renew-1")["before"], raw, "{n}");
        let said = set_aside(&hub);
        assert!(said.contains(&format!("landed as {main}")), "{n} {said}");
        assert_eq!(refused(&hub), ["land-35"], "{n}");
        let landed = stated(&hub, LANDED);
        assert_eq!(landed.len(), 1, "{n}");
        assert_eq!(landed[0].body["merge"]["merge_commit"], main);
        assert_eq!(fleet.on(MAIN).await?, main);
        if n == 6 {
            // Its save kept the lease (hgl-ai#7299). Once that has ended, the loop of the
            // next lander takes it and writes the public view.
            assert_ne!(fleet.asks().await?, json!([]));
            fleet.clock.advance(seconds(600));
            tokio::select! {
                ended = lander.work() => panic!("the loop ended: {ended:?}"),
                () = hub.until(|hub| last_of(hub, QUEUE)["asks"] == json!([])) => {}
            }
        }
        assert_eq!(fleet.asks().await?, json!([]), "{n}");
        // One that the landing ended stays, and says so.
        let fence = own.doc_get(&fence_key).await?.unwrap();
        assert_eq!(fence.value["ended"] != true, later, "{n}");
        running.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_saved_renewal_replays_before_or_after_the_next_repair() -> Result<()> {
    for repair_first in [false, true] {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        left_queued(&fleet).await?;
        let (at, _) = edit(&fleet, |value| value["_lease"] = json!(7)).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        let ask = renewal(&fleet, at);
        tokio::pin!(ask);
        held_at(&hub, ask.as_mut(), &format!("wrote:{KEY}"), is_renewed).await;
        let ended = running.stop_unless(async {}).await;
        assert!(ended.is_none(), "{ended:?}");
        drop(lander);

        let own = fleet.hub("lander");
        let before = own.doc_get(COPY).await?.unwrap().value;
        let set_aside = last_of(&hub, KEY)["renewed"]["renew-1"].clone();
        assert!(set_aside.is_array());
        let (damaged_at, _) = edit(&fleet, |value| value["_lease"] = json!(7)).await?;

        // Hold the redelivery so the next repair can go first in that case.
        let mut requests = own.requests("lander").await?;
        let replay = requests.next().await.unwrap()?;
        assert_eq!(replay.message.as_ref().unwrap().env.id, "renew-1");
        let (_lander, mut running) = fleet.start(fleet.site()).await?;
        let receiver = receiver(&fleet)?;
        let repair = renewal_by(&fleet, "renew-2", damaged_at, &receiver);
        if repair_first {
            done(repair.await?);
            drop(replay);
        } else {
            drop(replay);
            tokio::select! {
                biased;
                reply = ask.as_mut() => panic!("answered before repair: {reply:?}"),
                _ = running.wait(|s| s.deferred.iter().any(|id| id == "renew-1")) => {}
            }
            assert_eq!(own.doc_get(KEY).await?.unwrap().revision.0, damaged_at);
            done(repair.await?);
        }
        let (reply, _) = reply_of(&fleet, &mut running, ask).await?;
        done(reply);
        let answer = record(&hub, "renew-1");
        assert_eq!(answer["before"], before);
        assert_eq!(answer["set_aside"], set_aside);
        assert_eq!(writes_of(&hub, COPY), 1);
        running.stop().await?;
    }
    Ok(())
}

/// Only the lease is at fault, and the lander is gone after it kept the copy. A document that
/// somebody else has mended by then is no work of this renewal.
#[tokio::test]
async fn a_renewal_that_has_only_its_copy_claims_no_repair_of_another() -> Result<()> {
    for mended in [false, true] {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        left_queued(&fleet).await?;
        let (at, _) = edit(&fleet, |value| value["_lease"] = json!(7)).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        let ask = renewal(&fleet, at);
        tokio::pin!(ask);
        let point = format!("put:{KEY}");
        held_at(&hub, ask.as_mut(), &point, |hub| writes_of(hub, COPY) > 0).await;
        let (_lander, mut running) = restarted(&fleet, &hub, lander, running).await?;
        if mended {
            edit(&fleet, |_| ()).await?;
        }
        let (reply, _) = reply_of(&fleet, &mut running, ask).await?;
        if mended {
            let why = refusal(reply);
            assert!(why.contains("the lander can read"), "{why}");
        } else {
            done(reply);
            assert!(set_aside(&hub).contains("_lease"));
        }
        assert_eq!(fleet.asks().await?[0]["request"], "land-34");
        assert!(refused(&hub).is_empty());
        running.stop().await?;
    }
    Ok(())
}

/// The forge's address leads to another repository after the first answer.
#[tokio::test]
async fn a_forge_that_changes_during_the_renewal_gets_no_mark() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    left_open(&fleet, &hub, true).await?;
    let (at, _) = edit(&fleet, |value| value["attempt"] = json!(7)).await?;
    let mark = fleet.on(MARK).await?;
    let (_lander, mut running) = fleet.start(fleet.site()).await?;
    let ask = renewal(&fleet, at);
    let hook = fleet.rig.primary.path().join("hooks/on-identity");
    // The question itself is still answered with the old one.
    let other = hgl_ai_kit::hub::new_id();
    std::fs::write(hook, format!("printf {other} >\"$here/id\"\n"))?;
    tokio::pin!(ask);
    let (reply, waited) = reply_of(&fleet, &mut running, ask).await?;
    let why = refusal(reply);
    assert!(why.contains("does not have that receiver"), "{why}");
    assert_eq!(waited, 1);
    assert_eq!(fleet.on(MARK).await?, mark);
    assert!(stated(&hub, LANDED).is_empty() && refused(&hub).is_empty());
    assert_eq!(writes_of(&hub, PLAN), 0);
    running.stop().await?;
    Ok(())
}

/// The row alone does not show the attempt that it had.
#[tokio::test]
async fn the_ask_of_a_missed_attempt_has_a_new_revision_whatever_its_row_shows() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    left_open(&fleet, &hub, false).await?;
    let tried = attempt_of(&hub)["ask"]["revision"].as_u64().unwrap();
    let (at, _) = edit(&fleet, |value| {
        let row = value["asks"][0].as_object_mut().unwrap();
        row.remove("under_way");
        row["revision"] = json!(1);
    })
    .await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    done(renewal(&fleet, at).await?);
    assert_eq!(fleet.asks().await?[0]["revision"], tried + 1);
    assert!(refused(&hub).is_empty());
    running.stop().await?;
    Ok(())
}

/// The public queue does not have it yet. Its row names another request, or its target is
/// left in the events alone: in a status, or in what Forge told of the pull request. By
/// that it is not certain which head it was for, and the record says so. The push can be one
/// that the asker has read of and the lander has not. An older one that Forge tells of after
/// it changes nothing, and one that is opened again is at the head that it has then.
#[tokio::test]
async fn a_damaged_ask_that_only_the_old_queue_had_is_refused_by_its_own_request() -> Result<()> {
    for damage in ["request", "status", "forge", "pushed", "late", "reopened"] {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        left_queued(&fleet).await?;
        let mut head = fleet.rig.staged.head.clone();
        if damage == "status" {
            let about = fleet.landing().about.unwrap();
            let status = Draft::new(STATUS, json!({"request":"land-34"}));
            fleet.hub("lander").publish(status.about(about)).await?;
        }
        let (at, _) = edit(&fleet, |value| {
            if damage == "request" {
                value["asks"][0]["request"] = json!("another");
                return;
            }
            value["asks"][0]["head"] = json!(7);
            value["accepted"]["land-34"] = json!(7);
            if damage == "status" {
                value["asks"][0]["pr"] = json!("34");
            }
        })
        .await?;
        owe_public(&fleet, json!([])).await?;
        let (_lander, mut running) = fleet.start(fleet.site()).await?;
        if matches!(damage, "pushed" | "late" | "reopened") {
            // The lander gets past no event from here on, and still takes requests.
            for _ in 0..20 {
                hub.cut(EVIDENCE, 0);
            }
            let (old, new) = (head.clone(), "e".repeat(40));
            let push = |n: u64| json!({"kind":"pull-request-synchronized","push":n});
            let mut told = vec![("push-11", push(11), Some(&new))];
            match damage {
                "late" => told.push(("push-10", push(10), Some(&old))),
                "reopened" => {
                    let closed =
                        json!({"kind":"pull-request-closed","closed_at":"2026-12-18T17:00:00Z"});
                    told.push(("closed", closed, None));
                    let opened = json!({"kind":"pull-request-opened"});
                    told.push(("reopened", opened, Some(&old)));
                }
                _ => {}
            }
            for (id, body, to) in told {
                let mut about = fleet.landing().about.unwrap();
                about.head = to.cloned();
                let event = Draft::new("evt.forge.pr", body).id(id).about(about);
                fleet.hub("forge").publish(event).await?;
            }
            if damage != "reopened" {
                head = new;
            }
            running.wait(|s| s.stuck.is_some()).await;
        }
        done(renewal(&fleet, at).await?);
        let guessed = set_aside(&hub).contains("the head is not known");
        let by_forge = !matches!(damage, "request" | "status");
        assert_eq!(guessed, by_forge, "{}", set_aside(&hub));
        let told = stated(&hub, REFUSED);
        let told = told.iter().find(|m| m.body["request"] == "land-34");
        let about = told.unwrap().env.about.as_ref().unwrap();
        assert_eq!((about.pr, about.head.as_ref()), (Some(34), Some(&head)));
        assert_eq!(fleet.asks().await?, json!([]));
        running.stop().await?;
    }
    Ok(())
}

/// The head came onto `main` with another change, and nobody has told the asker.
#[tokio::test]
async fn an_ask_whose_head_is_on_main_without_a_landing_is_refused() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    left_queued(&fleet).await?;
    let to_head = ["update-ref", MAIN, &fleet.rig.staged.head];
    fleet.rig.primary.run_checked(&to_head, None, None).await?;
    spoil(&fleet, KEY, &json!("text")).await?;
    let at = fleet.hub("lander").doc_get(KEY).await?.unwrap().revision;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    done(renewal(&fleet, at.0).await?);
    assert_eq!(refused(&hub), ["land-34"]);
    running.stop().await?;
    Ok(())
}

/// The public queue alone has the ask, which came in the second of an earlier landing of its
/// head or after it. No event ended it.
#[tokio::test]
async fn an_ask_from_the_second_of_a_landing_is_refused_and_an_older_one_is_over() -> Result<()> {
    for later in [false, true] {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        left_queued(&fleet).await?;
        let s = fleet.rig.staged.clone();
        let merge = super::follow::merged(&fleet, &s.main, &s.head).await?;
        let body = json!({"units":[],"mark":"owner",
            "merge":{"merge_commit":merge,"resulting_main":merge}});
        let digest = {
            use sha2::{Digest, Sha256};
            format!("{:x}", Sha256::digest(format!("demo\u{0}34\u{0}{merge}")))
        };
        let event = Draft::new(LANDED, body).id(format!("merged-{}", &digest[..24]));
        let about = fleet.landing().about.unwrap();
        let mut row = fleet.asks().await?[0].clone();
        let now = fleet.clock.now() - seconds(u32::from(later));
        row["asked_at"] = json!(utc_stamp(now));
        fleet.hub("lander").publish(event.about(about)).await?;
        owe_public(&fleet, json!([row])).await?;
        spoil(&fleet, KEY, &json!("text")).await?;
        let at = fleet.hub("lander").doc_get(KEY).await?.unwrap().revision;
        let (_lander, running) = fleet.start(fleet.site()).await?;
        done(renewal(&fleet, at.0).await?);
        assert_eq!(refused(&hub).is_empty(), later);
        running.stop().await?;
    }
    Ok(())
}

/// Another renewal had stated that the ask is lost, and then somebody mended its row.
#[tokio::test]
async fn an_ask_that_an_earlier_renewal_refused_does_not_come_back() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    left_queued(&fleet).await?;
    let body = json!({"failure":"blocked","kind":"BLOCKED","retry":false,"request":"land-34",
        "line":"demo#34: the lander's saved queue was lost: ask again BLOCKED"});
    let id = hgl_ai_lander::standing::refused_id("land-34");
    let event = Draft::new(REFUSED, body).id(id);
    let event = event.about(fleet.landing().about.unwrap());
    fleet.hub("lander").publish(event).await?;
    let (at, _) = edit(&fleet, |value| value["fences"] = json!(7)).await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    done(renewal(&fleet, at).await?);
    assert_eq!(fleet.asks().await?, json!([]));
    assert_eq!(refused(&hub), ["land-34"]);
    running.stop().await?;
    Ok(())
}

/// The refusal was decided and not stated. The ask ends by it, also where its row shows
/// another revision, and where the decision itself does not read.
#[tokio::test]
async fn an_ask_that_was_to_be_refused_is_not_judged_again() -> Result<()> {
    for reads in [true, false] {
        let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        left_queued(&fleet).await?;
        let line = "demo#34: decided before BLOCKED";
        let (at, _) = edit(&fleet, |value| {
            let body = json!({"failure":"blocked","kind":"BLOCKED","line":line,"retry":false,
                "request":"land-34"});
            value["refusal"] = json!({"ask":value["asks"][0],"body":body});
            value["asks"][0]["revision"] = json!(6);
            if !reads {
                value["refusal"]["body"] = json!(7);
            }
        })
        .await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        done(renewal(&fleet, at).await?);
        retried(&fleet, &lander, &hub, &idle, ended).await;
        let told = stated(&hub, REFUSED);
        assert_eq!(told.len(), 1);
        assert_eq!(told[0].body["request"], "land-34");
        assert_eq!(told[0].body["line"] == line, reads);
        assert!(stated(&hub, LANDED).is_empty());
        running.stop().await?;
    }
    Ok(())
}

/// The landing of an override could not be stated, and then its attempt cannot be read. The
/// override itself is still to be answered.
#[tokio::test]
async fn a_lost_attempt_of_an_override_is_stated_with_what_was_saved_of_it() -> Result<()> {
    for damage in ["mark", "head", "over"] {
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
                let attempt = &mut value["attempt"];
                match damage {
                    "mark" => attempt["mark"] = json!(7),
                    "head" => attempt["ask"]["head"] = json!(7),
                    _ => attempt["over"]["unmet"] = json!(7),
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
        if damage != "over" {
            assert_eq!(body["mark"], "override");
            assert_eq!(body["override"]["request"], "merge-1");
        } else {
            assert_eq!(body["mark"], "owner");
        }
        running.stop().await?;
    }
    Ok(())
}

/// The kit has asked this many times by now, and there is no answer.
async fn put_off(
    ask: Pin<&mut impl Future<Output = Result<Reply>>>,
    running: &mut Running,
    times: usize,
) {
    tokio::select! {
        biased;
        reply = ask => panic!("answered before the renewal: {reply:?}"),
        _ = running.wait(move |s| s.deferred.len() >= times) => {}
    }
}

/// The override landed, and then the saved queue cannot be read (hgl-ai#5258).
#[tokio::test]
async fn an_override_that_landed_is_not_refused_while_the_queue_cannot_be_read() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let (lander, mut running) = fleet.start(fleet.site()).await?;
    hub.cut(LANDED, 0);
    let act = async {
        let ask = fleet.ask("operator", over(&fleet, "merge-1"));
        tokio::pin!(ask);
        put_off(ask.as_mut(), &mut running, 1).await;
        let (at, _) = edit(&fleet, |value| value["attempt"]["mark"] = json!(7)).await?;
        fleet.clock.advance(seconds(RETRY));
        put_off(ask.as_mut(), &mut running, 2).await;
        done(renewal(&fleet, at).await?);
        fleet.clock.advance(seconds(RETRY));
        ask.await
    };
    done(serving(&lander, act).await?);
    let kept = record(&hub, "merge-1");
    assert_eq!(kept["outcome"], "done");
    assert_eq!(kept["after"]["merge_commit"], fleet.on(MAIN).await?);
    assert_eq!(stated(&hub, LANDED).len(), 1);
    running.stop().await?;
    Ok(())
}

/// The override landed, and then its attempt cannot be read (hgl-ai#5283): as a whole, only the
/// request in it ("part"), or all but a request that nobody made ("missing"). The event names
/// the override where the landing was stated, else the mark on the forge. Another open request
/// for the head ("other") never gets the landing, also where the claim of the right one is lost
/// or does not read.
#[tokio::test]
async fn an_override_that_landed_is_answered_where_nothing_of_its_attempt_reads() -> Result<()> {
    for case in [
        "alone",
        "other",
        "stated",
        "stated other",
        "part",
        "part stated other",
        "missing",
        "missing stated other",
        "other, claim lost",
        "other, claim unread",
    ] {
        let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
        let (lander, mut running) = fleet.start(fleet.site()).await?;
        hub.cut(LANDED, 0);
        let own = fleet.hub("lander");
        let known = !case.contains("claim");
        let act = async {
            let ask = fleet.ask("operator", over(&fleet, "merge-1"));
            tokio::pin!(ask);
            put_off(ask.as_mut(), &mut running, 1).await;
            let first = "doc.lander.override-claim.merge-1";
            if case.contains("other") {
                let mut claim = own.doc_get(first).await?.unwrap().value;
                claim["request"] = json!("merge-2");
                claim["env"]["id"] = json!("merge-2");
                own.doc_create("doc.lander.override-claim.merge-2", claim)
                    .await?;
            }
            let mut attempt = Value::Null;
            // After the other claim, so the order of the two writes tells nothing.
            let (at, _) = edit(&fleet, |value| {
                attempt = value["attempt"].clone();
                assert_eq!(attempt["state"], "Landed");
                if case.starts_with("part") {
                    value["attempt"]["ask"]["request"] = json!(7);
                } else if case.starts_with("missing") {
                    value["attempt"] = json!({"ask":{"request":"missing"}});
                } else {
                    value["attempt"] = json!(7);
                }
            })
            .await?;
            // As a lander that stopped before it saved that it had stated it.
            if case.contains("stated") {
                let saved = Record::deserialize(&attempt)?;
                own.publish(saved.landed()?).await?;
            }
            fleet.clock.advance(seconds(RETRY));
            put_off(ask.as_mut(), &mut running, 2).await;
            if case.contains("claim") {
                let mut claim = own.doc_get(first).await?.unwrap();
                if case.ends_with("lost") {
                    own.doc_delete(first, claim.revision).await?;
                } else {
                    claim.value["event"] = Value::Null;
                    own.doc_update(first, claim.value, claim.revision).await?;
                }
            }
            done(renewal(&fleet, at).await?);
            let ends = last_of(&hub, KEY)["ends"].clone();
            assert_eq!(ends.get("merge-1").is_some(), known, "{case}: {ends}");
            assert!(ends.get("merge-2").is_none(), "{case}: {ends}");
            fleet.clock.advance(seconds(RETRY));
            ask.await
        };
        let reply = serving(&lander, act).await?;
        let main = fleet.on(MAIN).await?;
        if known {
            done(reply);
            let kept = record(&hub, "merge-1");
            assert_eq!(kept["outcome"], "done", "{case}");
            assert_eq!(kept["after"]["merge_commit"], main, "{case}");
        } else {
            refusal(reply);
        }
        let landed = stated(&hub, LANDED);
        assert_eq!(landed.len(), 1, "{case}");
        assert_eq!(landed[0].body["merge"]["merge_commit"], main, "{case}");
        // What it set aside is lost with the attempt, unless that reads or it was stated before.
        let mark = match case.contains("stated") || case == "part" {
            true => "override",
            false => "owner",
        };
        assert_eq!(landed[0].body["mark"], mark, "{case}");
        running.stop().await?;
    }
    Ok(())
}

/// The drop is saved and not answered, and then the saved queue cannot be read. So too where
/// the settings no longer allow the drop, in the same run or in the next one.
#[tokio::test]
async fn a_saved_drop_is_not_refused_while_the_queue_cannot_be_read() -> Result<()> {
    for (allowed, restarts) in [(true, false), (false, false), (false, true)] {
        let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
        let (mut lander, mut running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        hub.cut(QUEUE, 0);
        let item = json!({"repo":"demo","pr":34,"head":fleet.rig.staged.head,
            "at":1,"id":"land-34"});
        let body = json!({"way":"drop","item":item,"reason":"stuck"});
        let request = Draft::new("req.lander.override", body).id("drop-1");
        let ask = fleet.ask("operator", request);
        tokio::pin!(ask);
        put_off(ask.as_mut(), &mut running, 1).await;
        let (at, _) = edit(&fleet, |value| value["fences"] = json!(7)).await?;
        let landing = fleet.dir.path().join("landing.toml");
        let text = std::fs::read_to_string(&landing)?;
        if !allowed {
            std::fs::write(&landing, text.replace("['operator']", "[]"))?;
        }
        let mut times = 2;
        if restarts {
            running.stop().await?;
            drop(lander);
            (lander, running) = fleet.start(fleet.site()).await?;
            times = 1;
        }
        fleet.clock.advance(seconds(RETRY));
        put_off(ask.as_mut(), &mut running, times).await;
        std::fs::write(&landing, text)?;
        done(renewal(&fleet, at).await?);
        fleet.clock.advance(seconds(RETRY));
        done(ask.await?);
        assert_eq!(record(&hub, "drop-1")["outcome"], "done");
        assert_eq!(fleet.asks().await?, json!([]));
        assert!(refused(&hub).is_empty());
        running.stop().await?;
        drop(lander);
    }
    Ok(())
}

/// An operator set the landing of 34 aside as missed, so nothing states it. Then the attempt
/// of 35 is lost, which did not land. What tells the two apart is the attempt, or any one part
/// of it, or where none of it reads the record of the `set-aside`, also where the ask in that
/// is damaged: in its own document, or in its row in dispatch, beside a document that has lost
/// the decision ("thin": with the ask damaged too, "bare": with a sound ask, "undone": with one
/// and the state of a push that landed). The row can also be sound, beside such a document, or
/// be the one of the old form beside damaged ones ("legacy"), also where the document is of
/// another ask ("other") and stays, with a decision too beside a damaged row ("both").
#[tokio::test]
async fn an_older_landing_that_is_not_stated_is_not_that_of_a_lost_attempt() -> Result<()> {
    for case in [
        "attempt",
        "stale",
        "pair",
        "whole",
        "quiet",
        "ask",
        "staged",
        "aside",
        "revision",
        "row",
        "thin",
        "bare",
        "undone",
        "thin taken",
        "undone taken",
        "bare sound",
        "undone sound",
        "legacy",
        "legacy other",
        "legacy both",
    ] {
        let (left, with) = case.split_once(' ').unwrap_or((case, ""));
        // The name for the copy of one of the two values holds another.
        let taken = with == "taken";
        let by_record = [
            "aside", "revision", "row", "thin", "bare", "undone", "legacy",
        ]
        .contains(&left);
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        left_open(&fleet, &hub, true).await?;
        let main = fleet.on(MAIN).await?;
        let open = attempt_of(&hub);
        let (lander, running) = fleet.start(fleet.site()).await?;
        done(aside(&fleet, "aside", &open, &[("outcome", "missed")]).await?);
        let (head, _) = second_change(&fleet).await?;
        ask_35(&fleet, &head).await?;
        running.stop().await?;
        drop(lander);
        fleet.clock.advance(seconds(600));
        let own = fleet.hub("lander");
        let archive = "doc.lander.dropped.demo.aside";
        let saved = own.doc_get(archive).await?.unwrap();
        let mut sound = saved.value.clone();
        assert_eq!(sound["aside"]["outcome"], "missed");
        if left == "undone" {
            sound["aside"]["state"] = json!("Landed");
        }
        let mut damaged = sound.clone();
        damaged["ask"]["revision"] = json!("text");
        let mut archived = match left {
            "bare" | "undone" => sound.clone(),
            _ => damaged.clone(),
        };
        if left == "thin" {
            let aside = archived["aside"].as_object_mut().unwrap();
            aside.insert("state".into(), json!("Dispatched"));
            aside.remove("outcome");
        } else if left == "bare" {
            archived.as_object_mut().unwrap().remove("aside");
        } else if left == "undone" {
            archived["aside"].as_object_mut().unwrap().remove("outcome");
        }
        let another = with == "other" || with == "both";
        if another {
            archived = sound.clone();
            archived["ask"]["pr"] = json!(36);
        }
        if with == "other" {
            archived.as_object_mut().unwrap().remove("aside");
        }
        let copied = match left {
            "thin" => damaged.clone(),
            _ => archived.clone(),
        };
        let copy = {
            use sha2::{Digest, Sha256};
            let digest = format!("{:x}", Sha256::digest(copied.to_string()));
            format!("doc.lander.unread.dropped.demo.aside.{}", &digest[..16])
        };
        if taken {
            own.doc_create(&copy, json!(7)).await?;
        }
        if ["revision", "thin", "bare", "undone"].contains(&left) || another {
            own.doc_update(archive, archived.clone(), saved.revision)
                .await?;
        }
        let (at, _) = edit(&fleet, |value| {
            if by_record {
                value["attempt"] = json!(7);
                if ["row", "thin", "bare", "undone"].contains(&left) {
                    let row = if with == "sound" { &sound } else { &damaged };
                    value["drops"] = json!([row]);
                } else if left == "legacy" {
                    value["drops"] = json!(7);
                    let row = if with == "both" { &damaged } else { &sound };
                    value["dropped"] = row.clone();
                }
                return;
            }
            value.as_object_mut().unwrap().remove("drops");
            if left == "ask" || left == "staged" {
                value["attempt"] = json!({});
                value["attempt"][left] = json!({"pr":35});
                return;
            }
            let row = &mut value["asks"][0];
            if left != "quiet" {
                row["under_way"] = json!(true);
                row["revision"] = json!(2);
            }
            let mut attempt = open.clone();
            attempt["ask"] = row.clone();
            attempt["nonce"] = json!("nonce-35");
            // Else one of the two pairs still names the landing of 34, and all the rest does not.
            if left == "pair" {
                attempt["ask"]["pr"] = open["ask"]["pr"].clone();
                attempt["ask"]["head"] = open["ask"]["head"].clone();
            }
            // The whole ask is that of 34, also where no row is under way.
            if left == "whole" || left == "quiet" {
                attempt["ask"] = open["ask"].clone();
            }
            if left != "stale" {
                attempt["staged"]["pr"] = json!(35);
                attempt["staged"]["head"] = json!(head);
            }
            attempt["staged"]["merge"] = json!("d".repeat(40));
            attempt["mark"] = json!(7);
            value["attempt"] = attempt;
        })
        .await?;
        if !by_record || left == "row" || case == "legacy" {
            // As where the landing was stated once, and its event is gone. Or the row in
            // dispatch is all there is.
            for key in own.doc_keys("doc.lander.dropped.demo.").await? {
                let revision = own.doc_get(&key).await?.unwrap().revision;
                own.doc_delete(&key, revision).await?;
            }
        }
        let (lander, running) = fleet.start(fleet.site()).await?;
        done(renewal(&fleet, at).await?);
        assert!(stated(&hub, LANDED).is_empty(), "{case}");
        if left != "quiet" {
            assert!(refused(&hub).is_empty(), "{case}");
        }
        let said = set_aside(&hub);
        assert!(said.contains("the attempt did not land"), "{said}");
        if case.starts_with("undone") {
            assert!(said.contains("shows that land-34 was dropped"), "{said}");
        }
        assert_eq!(fleet.asks().await?[0]["request"], "land-35");
        assert_eq!(fleet.on(MAIN).await?, main);
        if ["attempt", "stale", "pair", "whole", "quiet"].contains(&left) {
            let counted = last_of(&hub, KEY)["counted"].clone();
            let lost = json!({"nonce":"nonce-35","outcome":"lost"});
            assert!(counted.as_array().unwrap().contains(&lost), "{counted}");
        }
        running.stop().await?;
        drop(lander);
        if !by_record {
            continue;
        }
        if another {
            assert_eq!(own.doc_get(archive).await?.unwrap().value, archived);
        } else if ["bare", "undone", "legacy"].contains(&left) {
            assert_eq!(own.doc_get(archive).await?.unwrap().value, sound);
        }
        if taken {
            let spare = own.doc_get(&format!("{copy}.1")).await?.unwrap();
            assert_eq!(spare.value, copied, "{case}");
            assert_eq!(own.doc_get(&copy).await?.unwrap().value, 7);
        }
        // The override has its own answer, or waits where the ask does not read or the document
        // is of another one.
        let waits = another || ["revision", "row", "thin"].contains(&left);
        let answered = async || -> Result<()> {
            let read = Journal::dropped(own.as_ref(), "demo", "aside").await;
            if waits {
                let e = read.unwrap_err();
                assert!(e.is::<UnreadDrop>(), "{case}: {e:#}");
            } else {
                let (ask, after) = read?.unwrap();
                assert_eq!(
                    (json!(ask), &after),
                    (sound["ask"].clone(), &sound["aside"])
                );
            }
            Ok(())
        };
        answered().await?;
        // The decision outlives the renewal, also where the new queue loses its rows.
        fleet.clock.advance(seconds(600));
        let (at, _) = edit(&fleet, |value| {
            value["attempt"] = json!(7);
            value["drops"] = json!(7);
        })
        .await?;
        let (_lander, running) = fleet.start(fleet.site()).await?;
        done(renewal_by(&fleet, "renew-2", at, &receiver(&fleet)?).await?);
        assert!(stated(&hub, LANDED).is_empty(), "{case}");
        assert!(refused(&hub).is_empty(), "{case}");
        running.stop().await?;
        answered().await?;
    }
    Ok(())
}

/// Zero is no pull request, so it names no other attempt than the one that landed.
#[tokio::test]
async fn a_pull_request_of_zero_does_not_hide_a_landing() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    left_open(&fleet, &hub, true).await?;
    let main = fleet.on(MAIN).await?;
    let (at, _) = edit(&fleet, |value| {
        value["asks"] = json!([]);
        value["attempt"] = json!({"ask":{"pr":0},"staged":{"pr":0}});
    })
    .await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    done(renewal(&fleet, at).await?);
    let landed = stated(&hub, LANDED);
    assert_eq!(landed.len(), 1);
    assert_eq!(landed[0].body["merge"]["merge_commit"], main);
    running.stop().await?;
    Ok(())
}

/// No drop of it is known. It never comes back, and its asker is told: at once, or where the
/// attempt reads once its push is known to have missed, also if the hub fails just then.
#[tokio::test]
async fn the_ask_of_an_attempt_is_refused_where_a_drop_cannot_be_read_and_none_is_known()
-> Result<()> {
    type Damage = fn(&mut Value);
    let cases: [(bool, Damage); 7] = [
        (false, |value| *value = json!([7])),
        (false, |value| *value = json!({"asks":{}})),
        (false, |value| {
            value["attempt"]["mark"] = json!(7);
            value["dropping"] = json!(7);
        }),
        (true, |value| value["dropping"] = json!(7)),
        (true, |value| {
            value["dropping"] = value["asks"][0].clone();
            value["dropping"]["request"] = json!("land-35");
        }),
        // The name alone is no drop.
        (false, |value| {
            value["attempt"]["mark"] = json!(7);
            value["dropping"] = json!({"request":"land-34"});
        }),
        (true, |value| {
            value["dropping"] = json!({"request":"land-34"});
        }),
    ];
    for (n, (stays, damage)) in cases.into_iter().enumerate() {
        let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        left_open(&fleet, &hub, false).await?;
        let main = fleet.on(MAIN).await?;
        // The public queue shows it under way too.
        let (_, value) = edit(&fleet, |_| ()).await?;
        owe_public(&fleet, value["asks"].clone()).await?;
        let (at, _) = edit(&fleet, damage).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        done(renewal(&fleet, at).await?);
        assert_eq!(attempt_of(&hub).is_object(), stays, "{n}");
        assert_eq!(refused(&hub).is_empty(), stays, "{n}");
        if stays {
            hub.cut(REFUSED, 0);
        }
        let told = |hub: &MemoryHub| emptied(hub) && !refused(hub).is_empty();
        retried(&fleet, &lander, &hub, &idle, told).await;
        assert_eq!(refused(&hub), ["land-34"], "{n}");
        assert!(stated(&hub, LANDED).is_empty(), "{n}");
        assert_eq!(fleet.on(MAIN).await?, main, "{n}");
        running.stop().await?;
    }
    Ok(())
}

/// No request of it is kept after the renewal. Its asker sends it again under the same ID, as
/// where the answer was lost, also once the hub no longer has the event of its refusal.
#[tokio::test]
async fn an_ask_that_a_renewal_refused_is_not_queued_when_it_comes_again() -> Result<()> {
    for expired in [false, true] {
        let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
        left_queued(&fleet).await?;
        let (at, _) = edit(&fleet, |value| value["accepted"]["land-34"] = json!(7)).await?;
        let (_lander, running) = fleet.start(fleet.site()).await?;
        done(renewal(&fleet, at).await?);
        assert_eq!(refused(&hub), ["land-34"]);
        assert!(last_of(&hub, KEY)["accepted"].get("land-34").is_none());
        if expired {
            hub.remove(&stated(&hub, REFUSED)[0].place);
        }

        let reply = fleet.ask("coordinator", fleet.landing()).await?;
        assert_eq!(reply.value, None, "{reply:?}");
        let why = refusal(reply);
        assert!(why.contains("refused before"), "{why}");
        assert_eq!(fleet.asks().await?, json!([]));
        let again = fleet.landing().id("land-again");
        let reply = fleet.ask("coordinator", again).await?;
        assert_eq!(reply.state, Said::Accepted, "{reply:?}");
        assert_eq!(refused(&hub).len(), usize::from(!expired));
        running.stop().await?;
    }
    Ok(())
}

/// An ask of 35 is queued beside that of 34, and its refusal is decided.
fn refusing_35(value: &mut Value) {
    let mut sent = value["accepted"]["land-34"].clone();
    let seq = sent["seq"].as_u64().unwrap() + 1;
    sent["seq"] = json!(seq);
    sent["fixed"]["id"] = json!("land-35");
    sent["fixed"]["about"]["pr"] = json!(35);
    sent["fixed"]["about"]["issue"] = json!(13);
    value["accepted"]["land-35"] = sent;
    value["through"] = json!(seq);
    let mut ask = value["asks"][0].clone();
    ask.as_object_mut().unwrap().remove("under_way");
    ask["pr"] = json!(35);
    ask["issue"] = json!(13);
    ask["request"] = json!("land-35");
    ask["revision"] = json!(1);
    value["asks"].as_array_mut().unwrap().push(ask.clone());
    value["refusal"] = json!({"ask":ask,"body":{"failure":"blocked","kind":"BLOCKED",
        "line":"demo#35: stopped BLOCKED","retry":false,"request":"land-35"}});
}

/// The decided refusal of 35 cannot be stated, as its ID is taken. The attempt of 34 missed,
/// and its asker is told all the same.
#[tokio::test]
async fn a_refusal_that_cannot_be_stated_does_not_hold_up_the_end_of_another_ask() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    left_open(&fleet, &hub, false).await?;
    let (at, _) = edit(&fleet, |value| {
        refusing_35(value);
        value["dropping"] = json!(7);
    })
    .await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    done(renewal(&fleet, at).await?);
    assert_eq!(last_of(&hub, KEY)["refusal"]["ask"]["request"], "land-35");
    take_refused_id(&fleet, "land-35").await?;
    let told = |hub: &MemoryHub| !refused(hub).is_empty();
    retried(&fleet, &lander, &hub, &idle, told).await;
    assert_eq!(refused(&hub), ["land-34"]);
    assert!(stated(&hub, LANDED).is_empty());
    running.stop().await?;
    Ok(())
}

/// Take the ID that the event of this ask's refusal has, by an event that is no refusal.
async fn take_refused_id(fleet: &Fleet, request: &str) -> Result<()> {
    let id = hgl_ai_lander::standing::refused_id(request);
    let taken = Draft::new("evt.coordinator.decision", json!({})).id(id);
    fleet.hub("coordinator").publish(taken).await?;
    Ok(())
}

async fn is_owed(fleet: &Fleet) -> Result<bool> {
    Ok(fleet.hub("lander").doc_get(OWED).await?.is_some())
}

/// The refusal names the change that was asked for.
fn assert_refusal_of_34(fleet: &Fleet, hub: &MemoryHub) {
    let about = stated(hub, REFUSED).remove(0).env.about.unwrap();
    assert_eq!((about.pr, about.issue), (Some(34), Some(12)));
    assert_eq!(about.head.as_ref(), Some(&fleet.rig.staged.head));
}

/// The refusal of 34 is owed, by a document of which one part is damaged, and the queue has
/// the ask as open. It is told and does not land. A document beside it that names no request
/// stops nothing.
#[tokio::test]
async fn an_ask_whose_refusal_is_owed_is_told_and_does_not_land() -> Result<()> {
    for (damaged, by) in [("issue", 0), ("head", 0), ("pr", 35)] {
        let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        left_queued(&fleet).await?;
        let main = fleet.on(MAIN).await?;
        let mut target = json!({"pr":34,"head":fleet.rig.staged.head,"issue":12});
        target[damaged] = json!(by);
        let own = fleet.hub("lander");
        own.doc_create(OWED, target).await?;
        let bad = "doc.lander.owed.demo.bad.id";
        own.doc_create(bad, json!({"pr":34})).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        let told = |hub: &MemoryHub| emptied(hub) && !refused(hub).is_empty();
        retried(&fleet, &lander, &hub, &idle, told).await;
        assert_eq!(refused(&hub), ["land-34"], "{damaged}");
        assert_refusal_of_34(&fleet, &hub);
        assert!(stated(&hub, LANDED).is_empty(), "{damaged}");
        assert_eq!(fleet.on(MAIN).await?, main);
        assert!(own.doc_get(bad).await?.is_some());
        running.stop().await?;
    }
    Ok(())
}

/// The push of 34 landed while its refusal was owed, also by a document that no longer names
/// the head. The landing is stated and ends that.
#[tokio::test]
async fn a_landing_ends_the_refusal_that_is_owed_of_its_ask() -> Result<()> {
    for whole in [true, false] {
        let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        left_open(&fleet, &hub, true).await?;
        let mut target = json!({"pr":34,"head":fleet.rig.staged.head,"issue":12});
        if !whole {
            target["head"] = json!(0);
        }
        fleet.hub("lander").doc_create(OWED, target).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        let finished = |hub: &MemoryHub| attempt_of(hub)["state"] == "Finished";
        retried(&fleet, &lander, &hub, &idle, finished).await;
        assert!(!is_owed(&fleet).await?, "{whole}");
        assert_eq!(stated(&hub, LANDED).len(), 1);
        assert!(refused(&hub).is_empty());
        running.stop().await?;
    }
    Ok(())
}

/// The refusal of 35 is owed by a document that names the change of 34, whose push landed. Its
/// request says better what it was for: 35 is told, and does not land. Either the lander settles
/// the push of 34, or a renewal finds that landing.
#[tokio::test]
async fn a_landing_does_not_end_the_refusal_that_is_owed_of_another_change() -> Result<()> {
    for (queued, renewed) in [(true, false), (false, false), (false, true)] {
        let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
        left_open(&fleet, &hub, true).await?;
        let main = fleet.on(MAIN).await?;
        let target = json!({"pr":34,"head":fleet.rig.staged.head,"issue":12});
        let own = fleet.hub("lander");
        own.doc_create("doc.lander.owed.demo.land-35", target)
            .await?;
        let (at, _) = edit(&fleet, |value| {
            refusing_35(value);
            value["refusal"] = Value::Null;
            if !queued {
                value["asks"].as_array_mut().unwrap().pop();
            }
            if renewed {
                value["attempt"]["nonce"] = json!(7);
            }
        })
        .await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        if renewed {
            done(renewal(&fleet, at).await?);
        }
        let told = |hub: &MemoryHub| landed(hub) && !refused(hub).is_empty();
        retried(&fleet, &lander, &hub, &idle, told).await;
        assert_eq!(refused(&hub), ["land-35"], "{queued} {renewed}");
        let about = stated(&hub, REFUSED).remove(0).env.about.unwrap();
        assert_eq!((about.pr, about.issue), (Some(35), Some(13)));
        assert_eq!(stated(&hub, LANDED).len(), 1);
        assert_eq!(fleet.on(MAIN).await?, main);
        running.stop().await?;
    }
    Ok(())
}

/// Only the mark says that 34 was refused, and not that this was told. The renewal owes it, also
/// where the ask has left both queues and only its accepted request is there.
#[tokio::test]
async fn a_renewal_owes_the_refusal_of_which_only_the_mark_is_left() -> Result<()> {
    for open in [true, false] {
        let (fleet, hub, idle) = Fleet::watched(Work::Silent).await?;
        left_queued(&fleet).await?;
        let own = fleet.hub("lander");
        own.doc_create(LOST, json!({"request":"land-34"})).await?;
        if !open {
            owe_public(&fleet, json!([])).await?;
        }
        let (at, _) = edit(&fleet, |value| {
            value["fences"] = json!(7);
            if !open {
                value["asks"] = json!([]);
            }
        })
        .await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        done(renewal(&fleet, at).await?);
        assert_eq!(fleet.asks().await?, json!([]));
        assert!(set_aside(&hub).contains("land-34"), "{open}");
        let told = |hub: &MemoryHub| !refused(hub).is_empty();
        retried(&fleet, &lander, &hub, &idle, told).await;
        assert_eq!(refused(&hub), ["land-34"], "{open}");
        assert_refusal_of_34(&fleet, &hub);
        running.stop().await?;
    }
    Ok(())
}

/// The document of an override's own drop does not read. The override waits, and has its answer
/// once that is mended.
#[tokio::test]
async fn an_override_whose_saved_drop_cannot_be_read_is_not_refused() -> Result<()> {
    const DROPPED: &str = "doc.lander.dropped.demo.drop-34";
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    left_queued(&fleet).await?;
    let ask = last_of(&hub, KEY)["asks"][0].clone();
    let own = fleet.hub("lander");
    let bad = own.doc_create(DROPPED, json!({"by":7})).await?;
    let (_lander, mut running) = fleet.start(fleet.site()).await?;
    let item = json!({"repo":"demo","pr":34,"head":ask["head"],
        "at":ask["revision"],"id":"land-34"});
    let body = json!({"way":"drop","item":item,"reason":"stuck"});
    let request = Draft::new("req.lander.override", body).id("drop-34");
    let reply = fleet.ask("operator", request);
    tokio::pin!(reply);
    put_off(reply.as_mut(), &mut running, 1).await;
    let mended = json!({"by":"drop-34","ask":ask});
    own.doc_update(DROPPED, mended, bad).await?;
    fleet.clock.advance(seconds(RETRY));
    done(reply.await?);
    assert_eq!(record(&hub, "drop-34")["outcome"], "done");
    running.stop().await?;
    Ok(())
}

/// The document that owes the refusal of 34 has lost the head, or names another pull request,
/// also under a spare name whose first one is gone. The request in the damaged queue still says
/// what it was for.
#[tokio::test]
async fn a_renewal_mends_an_owed_refusal_by_the_ask_that_reads() -> Result<()> {
    for (lost, name) in [(true, OWED), (false, OWED), (false, owed::SPARE)] {
        let (fleet, hub, idle) = Fleet::watched(Work::Silent).await?;
        left_queued(&fleet).await?;
        let own = fleet.hub("lander");
        let head = json!(fleet.rig.staged.head);
        let target = match lost {
            true => json!({"pr":34}),
            false => json!({"pr":35,"head":head,"issue":12}),
        };
        own.doc_create(name, target).await?;
        own.doc_create(LOST, json!({"request":"land-34"})).await?;
        let (at, _) = edit(&fleet, |value| value["fences"] = json!(7)).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        done(renewal(&fleet, at).await?);
        assert_eq!(fleet.asks().await?, json!([]));
        let owed = own.doc_get(name).await?.unwrap().value;
        assert_eq!(owed, json!({"pr":34,"head":head,"issue":12}));
        let told = |hub: &MemoryHub| !refused(hub).is_empty();
        retried(&fleet, &lander, &hub, &idle, told).await;
        assert_refusal_of_34(&fleet, &hub);
        running.stop().await?;
    }
    Ok(())
}

/// The attempt of 34 missed, and its refusal is owed. Then the queue is damaged and renewed
/// again, and knows nothing of the ask. It stays owed, and is not taken when it comes again.
#[tokio::test]
async fn an_owed_refusal_outlives_another_renewal() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    left_open(&fleet, &hub, false).await?;
    let (at, _) = edit(&fleet, |value| value["dropping"] = json!(7)).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    done(renewal(&fleet, at).await?);
    take_refused_id(&fleet, "land-34").await?;
    let missed = |hub: &MemoryHub| attempt_of(hub)["state"] == "Missed";
    retried(&fleet, &lander, &hub, &idle, missed).await;
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));

    let (at, _) = edit(&fleet, |value| value["accepted"]["land-34"] = json!(7)).await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    done(renewal_by(&fleet, "renew-2", at, &receiver(&fleet)?).await?);
    assert!(is_owed(&fleet).await?);
    assert_eq!(last_of(&hub, LOST), json!({"request":"land-34"}));
    let why = refusal(fleet.ask("coordinator", fleet.landing()).await?);
    assert!(why.contains("refused before"), "{why}");
    assert_eq!(fleet.asks().await?, json!([]));
    running.stop().await?;
    Ok(())
}

/// The attempt of 34 missed, and its own refusal cannot be stated. The miss is saved, the
/// refusal stays owed, and 35 lands.
#[tokio::test]
async fn a_miss_whose_refusal_cannot_be_stated_holds_up_no_other_ask() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    left_open(&fleet, &hub, false).await?;
    let (at, _) = edit(&fleet, |value| value["dropping"] = json!(7)).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    done(renewal(&fleet, at).await?);
    take_refused_id(&fleet, "land-34").await?;
    let missed = |hub: &MemoryHub| attempt_of(hub)["state"] == "Missed";
    retried(&fleet, &lander, &hub, &idle, missed).await;
    assert!(is_owed(&fleet).await?);

    let (head, facts) = second_change(&fleet).await?;
    let turn = |m: &Message| m.env.kind == "evt.bridge.turn";
    let work = facts.iter().position(turn).unwrap();
    fleet.publish(&facts[..work]).await?;
    let seen = |hub: &MemoryHub| last_of(hub, VISITS)["seen"]["35"].is_object();
    retried(&fleet, &lander, &hub, &idle, seen).await;
    fleet.publish(&facts[work..]).await?;
    ask_35(&fleet, &head).await?;
    retried(&fleet, &lander, &hub, &idle, landed).await;
    let landed = stated(&hub, LANDED).pop().unwrap();
    assert_eq!(landed.env.about.unwrap().pr, Some(35));
    assert!(refused(&hub).is_empty());
    assert!(is_owed(&fleet).await?);
    running.stop().await?;
    Ok(())
}

/// An event has the ID of the refusal of 34 and is none. An ask that reads stays. One that is
/// lost is marked, also over a mark that names another, and its refusal is owed.
#[tokio::test]
async fn an_event_that_only_has_the_id_of_a_refusal_is_none() -> Result<()> {
    for lost in [false, true] {
        let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
        left_queued(&fleet).await?;
        take_refused_id(&fleet, "land-34").await?;
        let (at, _) = edit(&fleet, |value| match lost {
            true => value["accepted"]["land-34"] = json!(7),
            false => value["fences"] = json!(7),
        })
        .await?;
        if lost {
            let other = json!({"request":"another-id"});
            fleet.hub("lander").doc_create(LOST, other).await?;
        }
        let (_lander, running) = fleet.start(fleet.site()).await?;
        done(renewal(&fleet, at).await?);
        assert!(refused(&hub).is_empty());
        let asks = fleet.asks().await?;
        assert_eq!(is_owed(&fleet).await?, lost);
        if lost {
            assert_eq!(asks, json!([]));
            assert_eq!(last_of(&hub, LOST), json!({"request":"land-34"}));
        } else {
            assert_eq!(asks[0]["request"], "land-34");
            assert_eq!(last_of(&hub, LOST), Value::Null);
        }
        running.stop().await?;
    }
    Ok(())
}

/// The renewal finds the refusal of 34 and stops before its plan is saved. The hub no longer
/// has that event when it goes on.
#[tokio::test]
async fn a_refused_ask_stays_out_where_the_renewal_stopped_before_its_plan() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    left_queued(&fleet).await?;
    let id = hgl_ai_lander::standing::refused_id("land-34");
    let body = json!({"failure":"blocked","kind":"BLOCKED","line":"demo#34: stopped BLOCKED",
        "retry":false,"request":"land-34"});
    let event = Draft::new(REFUSED, body).id(id);
    fleet.hub("lander").publish(event).await?;
    let (at, _) = edit(&fleet, |value| value["fences"] = json!(7)).await?;
    let (_lander, mut running) = fleet.start(fleet.site()).await?;
    hub.cut(PLAN, 0);
    let ask = renewal(&fleet, at);
    tokio::pin!(ask);
    put_off(ask.as_mut(), &mut running, 1).await;
    hub.remove(&stated(&hub, REFUSED)[0].place);
    fleet.clock.advance(seconds(RETRY));
    done(ask.await?);
    assert_eq!(fleet.asks().await?, json!([]));
    assert_eq!(last_of(&hub, KEY)["asks"], json!([]));
    running.stop().await?;
    Ok(())
}

/// It gives no workspace.
struct NoGit;

#[async_trait]
impl Site for NoGit {
    async fn remotes(&self, _: &str, _: &Settings, _: Option<&Remotes>) -> Result<Option<Remotes>> {
        anyhow::bail!("cannot read a Git credential")
    }
}

/// The override acted and was not answered. The next lander cannot read the saved queue and
/// has no Git workspace, and remembers nothing of the override.
#[tokio::test]
async fn an_override_that_acted_is_not_refused_for_want_of_a_workspace() -> Result<()> {
    for merges in [true, false] {
        // An attempt is left open only once its gate has passed.
        let work = if merges { Work::Silent } else { Work::Pass };
        let (fleet, hub) = Fleet::on_memory(work).await?;
        if !merges {
            left_open(&fleet, &hub, false).await?;
        }
        let (lander, mut running) = fleet.start(fleet.site()).await?;
        // The public queue is written once as the journal is taken, and again after the save.
        let (point, after) = if merges { (LANDED, 0) } else { (QUEUE, 1) };
        hub.cut(point, after);
        let ask = async {
            if merges {
                return fleet.ask("operator", over(&fleet, "merge-1")).await;
            }
            let open = attempt_of(&hub);
            aside(&fleet, "aside", &open, &[("outcome", "missed")]).await
        };
        tokio::pin!(ask);
        let act = async {
            put_off(ask.as_mut(), &mut running, 1).await;
            running.stop().await?;
            Ok(())
        };
        serving(&lander, act).await?;
        drop(lander);
        let state = attempt_of(&hub)["state"].clone();
        assert_eq!(state == "Landed", merges, "{state}");
        let (at, _) = edit(&fleet, |value| {
            if merges {
                value["attempt"]["mark"] = json!(7);
            } else {
                value["fences"] = json!(7);
            }
        })
        .await?;

        let (lander, mut running) = fleet.start(Box::new(NoGit)).await?;
        let act = async {
            fleet.clock.advance(seconds(RETRY));
            put_off(ask.as_mut(), &mut running, 1).await;
            running.stop().await?;
            Ok(())
        };
        serving(&lander, act).await?;
        drop(lander);

        let (lander, mut running) = fleet.start(fleet.site()).await?;
        let act = async {
            done(renewal(&fleet, at).await?);
            // Put off by the lander before, it comes again at its time.
            fleet.clock.advance(seconds(RETRY));
            reply_of(&fleet, &mut running, ask.as_mut()).await
        };
        let (reply, _) = serving(&lander, act).await?;
        done(reply);
        let id = if merges { "merge-1" } else { "aside" };
        assert_eq!(record(&hub, id)["outcome"], "done");
        assert_eq!(stated(&hub, LANDED).len(), usize::from(merges));
        running.stop().await?;
    }
    Ok(())
}

/// The `set-aside` acted and was not answered, and then the ask in its saved row is damaged. The
/// row outlives the renewal: the override waits, and has its answer once the row is mended. A
/// document with a sound ask that lacks the outcome gets the row's, and answers at once.
#[tokio::test]
async fn a_set_aside_whose_saved_row_is_damaged_is_not_refused_after_a_renewal() -> Result<()> {
    const ARCHIVE: &str = "doc.lander.dropped.demo.aside";
    for state in ["Dispatched", "Landed"] {
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        left_open(&fleet, &hub, false).await?;
        let (lander, mut running) = fleet.start(fleet.site()).await?;
        hub.cut(QUEUE, 1);
        let open = attempt_of(&hub);
        let ask = aside(&fleet, "aside", &open, &[("outcome", "missed")]);
        tokio::pin!(ask);
        put_off(ask.as_mut(), &mut running, 1).await;
        running.stop().await?;
        drop(lander);
        let mut good = Value::Null;
        let (at, raw) = edit(&fleet, |value| {
            value["drops"][0]["aside"]["state"] = json!(state);
            good = value["drops"][0].clone();
            value["drops"][0]["ask"]["revision"] = json!("text");
        })
        .await?;
        assert_eq!(good["by"], "aside");
        let own = fleet.hub("lander");
        let archived = state == "Landed";
        if archived {
            let mut less = good.clone();
            less["aside"].as_object_mut().unwrap().remove("outcome");
            own.doc_create(ARCHIVE, less).await?;
        }

        let (mut lander, mut running) = fleet.start(fleet.site()).await?;
        done(renewal(&fleet, at).await?);
        let kept = own.doc_get(ARCHIVE).await?.unwrap();
        if archived {
            assert_eq!(kept.value, good);
        } else {
            let times = running.status().deferred.len() + 1;
            fleet.clock.advance(seconds(RETRY));
            put_off(ask.as_mut(), &mut running, times).await;
            // Once it has stopped, the time of the next try is set.
            running.stop().await?;
            drop(lander);
            assert_eq!(kept.value, raw["drops"][0]);
            let answers = stated(&hub, "evt.lander.override");
            assert!(answers.iter().all(|m| m.body["request"] != "aside"));
            own.doc_update(ARCHIVE, good.clone(), kept.revision).await?;
            (lander, running) = fleet.start(fleet.site()).await?;
        }
        fleet.clock.advance(seconds(RETRY));
        let (reply, _) = reply_of(&fleet, &mut running, ask.as_mut()).await?;
        done(reply);
        let said = record(&hub, "aside");
        assert_eq!(said["outcome"], "done");
        assert_eq!(said["after"], good["aside"], "{state}");
        assert!(stated(&hub, LANDED).is_empty());
        running.stop().await?;
        drop(lander);
    }
    Ok(())
}

/// The copy of the events is of an EVT that is gone, so nothing is decided by it.
#[tokio::test]
async fn a_renewal_waits_for_the_next_start_once_evt_was_made_again() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    left_queued(&fleet).await?;
    let (at, raw) = edit(&fleet, |value| add_bad_row(&fleet, value)).await?;
    let (_lander, mut running) = fleet.start(fleet.site()).await?;
    hub.remake_stream("EVT");
    let ask = renewal(&fleet, at);
    tokio::pin!(ask);
    tokio::select! {
        biased;
        reply = ask.as_mut() => panic!("{reply:?}"),
        _ = running.wait(|s| s.deferred.len() == 1) => {}
    }
    assert_eq!(writes_of(&hub, COPY), 0);
    let own = fleet.hub("lander");
    assert_eq!(own.doc_get(KEY).await?.unwrap().value, raw);
    running.stop().await?;
    Ok(())
}

/// hgl-ai#5255: EVT is made again while the plan is made, so its events are of two.
#[tokio::test]
async fn a_plan_made_while_evt_was_made_again_is_not_saved() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    left_queued(&fleet).await?;
    let (at, _) = edit(&fleet, |value| add_bad_row(&fleet, value)).await?;
    let (_lander, mut running) = fleet.start(fleet.site()).await?;
    // The first read of the plan.
    let public = hub.gate(&format!("get:{QUEUE}"));
    let ask = renewal(&fleet, at);
    tokio::pin!(ask);
    tokio::select! {
        biased;
        reply = ask.as_mut() => panic!("{reply:?}"),
        () = public.reached() => {}
    }
    hub.remake_stream("EVT");
    public.open();
    tokio::select! {
        biased;
        reply = ask.as_mut() => panic!("{reply:?}"),
        _ = running.wait(|s| s.deferred.len() == 1) => {}
    }
    assert!(writes_of(&hub, COPY) > 0);
    assert_eq!(writes_of(&hub, PLAN), 0);
    assert!(refused(&hub).is_empty());
    running.stop().await?;
    Ok(())
}

/// hgl-ai#5255: whatever the saved ask and attempt say.
#[tokio::test]
async fn a_lost_landing_is_stated_for_the_task_that_forge_names_now() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    left_open(&fleet, &hub, true).await?;
    let mut asks = fleet.asks().await?;
    asks[0]["issue"] = json!(13);
    owe_public(&fleet, asks).await?;
    let (at, _) = edit(&fleet, |value| {
        value["asks"][0]["issue"] = json!(13);
        value["accepted"]["land-34"]["fixed"]["about"]["issue"] = json!(13);
        value["attempt"]["ask"]["issue"] = json!(13);
        value["attempt"]["staged"]["tree"] = json!(7);
    })
    .await?;
    let (_lander, running) = fleet.start(fleet.site()).await?;
    done(renewal(&fleet, at).await?);
    let landed = stated(&hub, LANDED);
    assert_eq!(landed.len(), 1);
    assert_eq!(landed[0].env.about.as_ref().unwrap().issue, Some(12));
    running.stop().await?;
    Ok(())
}

/// hgl-ai#5255: the old document has a fence that the landing ends. Its own document is of an
/// earlier drop, or does not read, or a former holder writes it once the plan is made.
#[tokio::test]
async fn a_renewal_ends_the_fence_of_the_old_document_whatever_is_beside_it() -> Result<()> {
    for (inline, before, late) in [
        (true, Some(json!(1)), false),
        (true, Some(json!("text")), false),
        (true, None, true),
        (false, Some(json!("text")), false),
    ] {
        let case = format!("{inline} {before:?} {late}");
        let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
        left_open(&fleet, &hub, true).await?;
        let head = fleet.rig.staged.head.clone();
        let key = format!("doc.lander.fence.demo.34.12.{head}");
        let fence = |after: Value| json!({"pr":34,"task":12,"head":head,"after":after});
        let own = fleet.hub("lander");
        if let Some(after) = &before {
            own.doc_create(&key, fence(after.clone())).await?;
        }
        let (at, _) = edit(&fleet, |value| {
            value["attempt"] = json!(7);
            if inline {
                value["fences"] = json!([fence(json!(5))]);
            }
        })
        .await?;
        let (_lander, running) = fleet.start(fleet.site()).await?;
        if late {
            let plan = hub.gate(&format!("create:{PLAN}"));
            let (reply, made) = tokio::join!(renewal(&fleet, at), async {
                plan.reached().await;
                let made = own.doc_create(&key, fence(json!(5))).await;
                plan.open();
                made
            });
            made?;
            done(reply?);
        } else {
            done(renewal(&fleet, at).await?);
        }
        let left = own.doc_get(&key).await?.map(|doc| doc.value);
        if inline {
            let left = left.unwrap();
            assert_eq!(left["ended"], true, "{case}");
            assert_eq!(left["after"], 5, "{case}");
        } else {
            assert_eq!(left, None, "{case}");
        }
        if before == Some(json!("text")) {
            rebuilt(&fleet, &key, &fence(json!("text"))).await?;
        }
        running.stop().await?;
    }
    Ok(())
}
