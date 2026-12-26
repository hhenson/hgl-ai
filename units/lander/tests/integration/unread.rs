//! A saved document of the lander that cannot be read (hgl-ai#4478): it keeps the old
//! value, rebuilds the document and goes on. `queue_renew.rs` has the one that it does not
//! rebuild by itself.
use super::follow::{merged, recorded, told};
use super::loss::{is_turn, keep_worker, start};
use super::renew::second_change;
use super::repository::with_text;
use super::skip::{COMMAND, SKIPPED, astray, shown, skip};
use super::*;
use hgl_ai_lander::visits::Visits;

const BYHAND: &str = "doc.lander.byhand.demo";

/// Write this value over a saved document.
pub(super) async fn spoil(fleet: &Fleet, name: &str, value: &Value) -> Result<()> {
    let own = fleet.hub("lander");
    let doc = own.doc_get(name).await?.unwrap();
    own.doc_update(name, value.clone(), doc.revision).await?;
    Ok(())
}

/// The old value is kept whole, and the health check names the document.
pub(super) async fn rebuilt(fleet: &Fleet, name: &str, old: &Value) -> Result<()> {
    let own = fleet.hub("lander");
    let of = name.strip_prefix("doc.lander.").unwrap();
    let prefix = format!("doc.lander.unread.{of}.");
    let kept = own.doc_keys(&prefix).await?;
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(&own.doc_get(&kept[0]).await?.unwrap().value, old);
    let shown = health(fleet).await?;
    assert!(shown.contains(&kept[0]), "{shown}");
    Ok(())
}

/// The place after this merge is saved.
fn passed(hub: &MemoryHub, merge: &str) -> bool {
    let last = hub.writes().into_iter().rfind(|w| w.name == BYHAND);
    last.is_some_and(|w| w.value["mains"][0] == merge || w.value["mains"][1] == merge)
}

/// EVT held events before the lander first ran, and no longer has them.
#[tokio::test]
async fn a_change_lands_after_the_evidence_head_could_not_be_read() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    let mut gone = Vec::new();
    for _ in 0..2 {
        let filler = Draft::new("evt.coordinator.decision", json!({}));
        gone.push(fleet.hub("coordinator").publish(filler).await?.place);
    }
    let mut facts = fleet.facts().await?;
    keep_worker(&fleet, &facts).await?;
    let at = facts.iter().position(is_turn).unwrap();
    facts.insert(at, start(&facts));
    let (lander, mut running) = fleet.start(fleet.site()).await?;
    fleet.publish(&facts).await?;
    running
        .wait(|s| s.handled.len() >= gone.len() + facts.len())
        .await;
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));
    let doc = fleet.hub("lander").doc_get(EVIDENCE).await?.unwrap();
    for place in &gone {
        hub.remove(place);
    }
    let mut old = doc.value;
    assert!(old["seats"]["after"].as_u64() >= Some(2));
    old["pages"] = json!("unreadable");
    spoil(&fleet, EVIDENCE, &old).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    rebuilt(&fleet, EVIDENCE, &old).await?;
    let shown = health(&fleet).await?;
    assert!(
        shown.contains("EVT 1 to 2 is lost: a change lands only"),
        "{shown}"
    );
    fleet.ask("coordinator", fleet.landing()).await?;
    retried(&fleet, &lander, &hub, &idle, landed).await;
    let merge = stated(&hub, LANDED)[0].body["merge"]["merge_commit"].clone();
    assert_eq!(fleet.on(MAIN).await?, merge);
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_change_lands_with_evidence_from_after_its_visit_was_lost() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    let old = json!({"seen":{"34":{"visit":1}}});
    spoil(&fleet, VISITS, &old).await?;
    let facts = fleet.facts().await?;
    let at = facts.iter().position(|m| m.env.kind == "evt.bridge.turn");
    let (first, rest) = facts.split_at(at.unwrap());
    fleet.publish(first).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    // A review counts only after the visit is noted.
    let noted = |hub: &MemoryHub| {
        let last = hub.writes().into_iter().rfind(|w| w.name == VISITS);
        last.is_some_and(|w| w.value["seen"]["34"]["told"].is_u64())
    };
    retried(&fleet, &lander, &hub, &idle, noted).await;
    rebuilt(&fleet, VISITS, &old).await?;
    fleet.publish(rest).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    retried(&fleet, &lander, &hub, &idle, landed).await;
    assert_eq!(stated(&hub, LANDED).len(), 1);
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn merges_by_hand_are_read_again_from_the_start_and_recorded_once() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Pass).await?;
    let (ws, s) = (&fleet.rig.primary, fleet.rig.staged.clone());
    let first = merged(&fleet, &s.main, &s.head).await?;
    told(&fleet, "pr-34", 34, &s.head, &first).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| passed(hub, &first)).await;
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));

    let old = json!({"made":"unreadable","through":7});
    spoil(&fleet, BYHAND, &old).await?;
    let head = with_text(ws, &first, "docs/b", "3\n").await?;
    let second = merged(&fleet, &first, &head).await?;
    told(&fleet, "pr-35", 35, &head, &second).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| passed(hub, &second)).await;
    assert_eq!(recorded(&hub), [34, 35]);
    rebuilt(&fleet, BYHAND, &old).await?;
    running.stop().await?;
    Ok(())
}

/// The lander stands at both events again, as the place of the merges is lost too.
#[tokio::test]
async fn a_lost_row_of_the_skipped_merges_is_asked_for_again_and_the_other_stays() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    let s = fleet.rig.staged.clone();
    astray(&fleet).await?;
    told(&fleet, "pr-37", 37, &"c".repeat(40), &"b".repeat(40)).await?;
    let merge = merged(&fleet, &s.main, &s.head).await?;
    told(&fleet, "pr-34", 34, &s.head, &merge).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let act = async {
        shown(&fleet, &idle, COMMAND).await?;
        for (id, pr, event) in [("skip-1", 36, "pr-36"), ("skip-2", 37, "pr-37")] {
            let reply = skip(&fleet, id, pr, event).await?;
            assert_eq!(reply.state, Said::Done, "{reply:?}");
        }
        hub.until(|hub| passed(hub, &merge)).await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(seconds(600));

    let mut old = fleet.hub("lander").doc_get(SKIPPED).await?.unwrap().value;
    old["events"][0]["pr"] = json!("36");
    spoil(&fleet, SKIPPED, &old).await?;
    spoil(&fleet, BYHAND, &json!(null)).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let act = async {
        shown(&fleet, &idle, COMMAND).await?;
        rebuilt(&fleet, SKIPPED, &old).await?;
        let reply = skip(&fleet, "skip-3", 36, "pr-36").await?;
        assert_eq!(reply.state, Said::Done, "{reply:?}");
        hub.until(|hub| passed(hub, &merge)).await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert_eq!(recorded(&hub), [34]);
    running.stop().await?;
    Ok(())
}

/// Nothing is written over it, so a way past it can name its revision (hgl-ai#4371).
#[tokio::test]
async fn an_unreadable_dispatch_document_is_named_with_its_part_and_revision() -> Result<()> {
    let (fleet, hub, idle) = Fleet::watched(Work::Pass).await?;
    let own = fleet.hub("lander");
    let mut value = json!(hgl_ai_lander::queue::Queue::new("demo")?);
    value["attempt"] = Value::Null;
    let good = value.clone();
    value["fences"] = json!([{"pr":"36"}]);
    let revision = own.doc_create(KEY, value).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let want = format!(
        "demo: {KEY} at revision {} cannot be read: part `fences`: ",
        revision.0
    );
    let act = async {
        for _ in 0..2 {
            shown(&fleet, &idle, &want).await?;
            assert_eq!(own.doc_get(KEY).await?.unwrap().revision, revision);
            fleet.clock.advance(seconds(RETRY));
        }
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    spoil(&fleet, KEY, &good).await?;
    let taken = |hub: &MemoryHub| {
        let last = hub.writes().into_iter().rfind(|w| w.name == KEY);
        last.is_some_and(|w| w.value["_lease"].is_object())
    };
    retried(&fleet, &lander, &hub, &idle, taken).await;
    running.stop().await?;
    Ok(())
}

/// What was kept of the dropped ask of 34 cannot be read. An ask for another pull request is
/// taken all the same, and the document is rebuilt (hgl-ai#5258).
#[tokio::test]
async fn a_document_beside_the_queue_that_cannot_be_read_burns_no_ask() -> Result<()> {
    for of in ["newest", "fence", "spent", "place", "dropped"] {
        let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
        let (_lander, running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        dropped(&fleet, "land-34", "drop-1").await?;
        let (head, _) = second_change(&fleet).await?;
        let all = hub.stored();
        let mut asks = all.iter().filter_map(|s| s.decode().ok());
        let place = asks.find(|m| m.env.id == "land-34").unwrap().place.seq;
        let name = match of {
            "newest" => "doc.lander.newest.demo.34".to_owned(),
            "fence" => format!("doc.lander.fence.demo.34.12.{}", fleet.rig.staged.head),
            "spent" => "doc.lander.spent.demo.land-34".to_owned(),
            "dropped" => "doc.lander.dropped.demo.drop-1".to_owned(),
            _ => format!("doc.lander.place.demo.{place}"),
        };
        let own = fleet.hub("lander");
        let mut old = json!("text");
        if of == "dropped" {
            // It reads, and is of another override.
            old = own.doc_get(KEY).await?.unwrap().value["drops"][0].clone();
            assert_eq!(old["by"], "drop-1");
            old["by"] = json!("drop-2");
        }
        own.doc_create(&name, old.clone()).await?;
        let mut ask = fleet.landing_of("land-35", 35, &head);
        ask.about.as_mut().unwrap().issue = Some(13);
        let reply = fleet.ask("coordinator", ask).await?;
        assert_eq!(reply.state, Said::Accepted, "{of}: {reply:?}");
        rebuilt(&fleet, &name, &old).await?;
        running.stop().await?;
    }
    Ok(())
}

/// A document beside the queue reads and says something else than the row that is to move there.
/// It stays, and an ask for another pull request can come again (hgl-ai#5258).
#[tokio::test]
async fn a_conflicting_document_beside_the_queue_burns_no_ask() -> Result<()> {
    for of in ["spent", "place", "dropped"] {
        let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
        let (_lander, running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        dropped(&fleet, "land-34", "drop-1").await?;
        let (head, _) = second_change(&fleet).await?;
        let all = hub.stored();
        let mut asks = all.iter().filter_map(|s| s.decode().ok());
        let place = asks.find(|m| m.env.id == "land-34").unwrap().place.seq;
        let own = fleet.hub("lander");
        let (name, other) = match of {
            "spent" => {
                let intake = "2026-12-18T20:10:00Z";
                let other = json!({"seq":place,"intake":intake,"digest":"other","entry":"other"});
                ("doc.lander.spent.demo.land-34".to_owned(), other)
            }
            "place" => {
                let name = format!("doc.lander.place.demo.{place}");
                (name, json!({"request":"land-33"}))
            }
            _ => {
                let mut row = own.doc_get(KEY).await?.unwrap().value["drops"][0].clone();
                assert_eq!(row["by"], "drop-1");
                row["ask"]["pr"] = json!(36);
                ("doc.lander.dropped.demo.drop-1".to_owned(), row)
            }
        };
        let at = own.doc_create(&name, other.clone()).await?;
        let ask = |id: &str| {
            let mut ask = fleet.landing_of(id, 35, &head);
            ask.about.as_mut().unwrap().issue = Some(13);
            ask
        };
        let reply = fleet.ask("coordinator", ask("land-35")).await?;
        not_now(&reply, &format!("conflicting document {name}"));
        assert_eq!(own.doc_get(&name).await?.unwrap().value, other);
        own.doc_delete(&name, at).await?;
        let reply = fleet.ask("coordinator", ask("land-36")).await?;
        assert_eq!(reply.state, Said::Accepted, "{of}: {reply:?}");
        running.stop().await?;
    }
    Ok(())
}

/// The document of the ask's own place names no request, and goes. Or the one that says that
/// the ask was refused names another: the ask can be made again.
#[tokio::test]
async fn a_document_that_does_not_name_its_request_burns_no_ask() -> Result<()> {
    for lost in [false, true] {
        let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
        let (_lander, running) = fleet.start(fleet.site()).await?;
        let all = hub.stored();
        let requests = all.iter().filter(|s| s.place.stream == "REQ");
        let next = requests.map(|s| s.place.seq).max().unwrap_or(0) + 1;
        let (name, request) = match lost {
            true => ("doc.lander.lost.demo.land-34".to_owned(), "another-id"),
            false => (format!("doc.lander.place.demo.{next}"), ""),
        };
        let own = fleet.hub("lander");
        let old = json!({"request":request});
        let bad = own.doc_create(&name, old.clone()).await?;
        let reply = fleet.ask("coordinator", fleet.landing()).await?;
        if lost {
            assert_eq!(reply.state, Said::Refused, "{reply:?}");
            assert_eq!(reply.value, Some(json!({"again":true})), "{reply:?}");
            assert!(reply.reason.unwrap().contains(&name));
            own.doc_delete(&name, bad).await?;
            let again = fleet.landing().id("land-again");
            let reply = fleet.ask("coordinator", again).await?;
            assert_eq!(reply.state, Said::Accepted, "{reply:?}");
        } else {
            assert_eq!(reply.state, Said::Accepted, "{reply:?}");
            rebuilt(&fleet, &name, &old).await?;
        }
        running.stop().await?;
    }
    Ok(())
}

async fn tell_pr(fleet: &Fleet, pr: u64, kind: &str) -> Result<hgl_ai_kit::Place> {
    let draft = Draft::new("evt.forge.pr", json!({"kind": kind})).about(About {
        repo: Some("demo".into()),
        pr: Some(pr),
        ..Default::default()
    });
    Ok(fleet.hub("forge").publish(draft).await?.place)
}

/// hgl-ai#5390: a rebuilt visits document stays unsure across an EVT remake.
#[tokio::test]
async fn a_rebuilt_visits_document_stays_unsure_across_an_evt_remake() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    tell_pr(&fleet, 34, "pull-request-opened").await?;
    spoil(&fleet, VISITS, &json!({"seen":{"34":{"visit":1}}})).await?;
    Visits::load(fleet.hub("lander"), "demo").await?;
    let doc = fleet.hub("lander").doc_get(VISITS).await?.unwrap().value;
    let before = doc["unsure"].clone();
    assert!(before.is_object());

    hub.remake_stream("EVT");
    fleet.clock.advance(seconds(600));
    let (lander, running) = fleet.start(fleet.site()).await?;
    // Two rounds of `see()` in the new EVT must neither reset nor clear `unsure`.
    for kind in ["pull-request-opened", "pull-request-synchronized"] {
        let seq = tell_pr(&fleet, 36, kind).await?.seq;
        until(&lander, &hub, |hub| {
            let last = hub.writes().into_iter().rfind(|w| w.name == VISITS);
            last.is_some_and(|w| w.value["refused"]["36"]["told"] == seq)
        })
        .await;
    }
    let read = tell_pr(&fleet, 34, "pull-request-read").await?.seq;
    until(&lander, &hub, |hub| {
        let last = hub.writes().into_iter().rfind(|w| w.name == VISITS);
        last.is_some_and(|w| w.value["seen"]["34"]["told"] == read)
    })
    .await;
    let doc = fleet.hub("lander").doc_get(VISITS).await?.unwrap().value;
    assert_eq!(doc["unsure"], before);
    assert_eq!(doc["seen"]["34"]["first"], json!(false));
    let visits = Visits::load(fleet.hub("lander"), "demo").await?;
    assert_eq!(visits.began(34), Some(read + 1));
    running.stop().await?;
    Ok(())
}

/// hgl-ai#5390: a rebuilt visits document stays unsure across a missing EVT range.
#[tokio::test]
async fn a_rebuilt_visits_document_stays_unsure_across_a_missing_gap() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Work::Silent).await?;
    let lost = tell_pr(&fleet, 34, "pull-request-opened").await?;
    hub.remove(&lost);
    let second = tell_pr(&fleet, 36, "pull-request-opened").await?.seq;
    spoil(&fleet, VISITS, &json!({"seen":{"34":{"visit":1}}})).await?;
    Visits::load(fleet.hub("lander"), "demo").await?;
    let doc = fleet.hub("lander").doc_get(VISITS).await?.unwrap().value;
    let before = doc["unsure"].clone();
    assert!(before.is_object());

    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| {
        let last = hub.writes().into_iter().rfind(|w| w.name == VISITS);
        last.is_some_and(|w| w.value["refused"]["36"]["told"] == second)
    })
    .await;
    let read = tell_pr(&fleet, 34, "pull-request-read").await?.seq;
    until(&lander, &hub, |hub| {
        let last = hub.writes().into_iter().rfind(|w| w.name == VISITS);
        last.is_some_and(|w| w.value["seen"]["34"]["told"] == read)
    })
    .await;
    let doc = fleet.hub("lander").doc_get(VISITS).await?.unwrap().value;
    assert_eq!(doc["unsure"], before);
    assert_eq!(doc["seen"]["34"]["first"], json!(false));
    let visits = Visits::load(fleet.hub("lander"), "demo").await?;
    assert_eq!(visits.began(34), Some(read + 1));
    running.stop().await?;
    Ok(())
}
