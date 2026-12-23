//! What a failed save, an auxiliary read or an event during an attempt must not lose.
use super::review::asked;
use super::*;

fn state(doc: &Value, number: u64) -> Value {
    subject(&doc["read"], HERE, number)["transitions"]["state"].clone()
}

fn high(number: u64, from: u64) -> Vec<(u64, String, Option<u64>)> {
    vec![(number, "risk-high".into(), Some(from))]
}

#[tokio::test(start_paused = true)]
async fn a_binding_whose_save_failed_is_no_task_and_is_held_again() {
    let rig = Rig::unbound(World::new()).await.restarted().await;
    rig.idle().await;
    let hub = rig.bus.connect(ROLE);
    let bind_it = || rig.ingress.docs.risk.bind(&hub, "alpha", 40, 12);
    // The fence ends, and the hub does not have the binding.
    drop(bind_it().await.unwrap().unwrap());
    rig.idle().await;
    let doc = rig.doc().await.unwrap().value;
    assert_eq!(
        (&doc["state"], &doc["read"]["task"]),
        (&json!("read"), &Value::Null)
    );
    // So the next try holds the document until the save.
    let fence = bind_it().await.unwrap().expect("a fence for the save");
    let doc = rig.doc().await.unwrap().value;
    assert_eq!(doc["state"], "refreshing");
    // The hub has it this time, and the answer is lost.
    bind(&rig.bus, 40, 12).await;
    drop(fence);
    rig.idle().await;
    let doc = rig.doc().await.unwrap().value;
    assert_eq!(doc["read"]["task"]["to"]["number"], 12);
    assert!(bind_it().await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn a_record_that_only_another_read_of_the_timeline_showed_is_remembered() {
    // The closing set reads the timeline of 41, and the push that of 40.
    for (number, labels) in [(41, "issues/41/labels"), (40, "issues/40/labels")] {
        let rig = Rig::new().await;
        rig.idle().await;
        rig.world(|w| {
            let row = event(335, false, "risk-high", DATE, dev());
            w.item(number).timeline.push(row);
            // It is gone before the history itself is read.
            w.at(labels, 1, move |w| _ = w.item(number).timeline.pop());
        });
        let mut rig = rig;
        for id in ["a", "b"] {
            let doc = asked(&rig, id).await;
            assert_eq!(state(&doc, number), "unknown", "{number} {id}");
            assert_eq!(seen(&doc), high(number, 335), "{number} {id}");
            rig = rig.restarted().await;
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_record_that_only_the_last_look_at_the_pull_request_shows_is_remembered() {
    let rig = Rig::new().await;
    rig.idle().await;
    rig.world(|w| {
        // After the last read of a subject, and gone in the next attempt.
        w.at("issues/41/timeline?limit=50", 2, |w| {
            w.at("issues/40/timeline?page=0", 1, |w| {
                let row = event(335, false, "risk-high", DATE, dev());
                w.item(40).timeline.push(row);
                w.at("pulls/40", 1, |w| _ = w.item(40).timeline.pop());
            });
        });
    });
    let doc = asked(&rig, "a").await;
    assert_eq!(rig.world(|w| w.changes.len()), 0);
    assert_eq!(
        (state(&doc, 40), seen(&doc)),
        (json!("unknown"), high(40, 335))
    );
}

#[tokio::test(start_paused = true)]
async fn a_label_on_an_issue_that_is_out_of_the_set_is_a_later_sighting() {
    let rig = Rig::new().await;
    rig.world(|w| w.item(41).labels = vec!["risk-high".into()]);
    asked(&rig, "a").await;
    rig.world(|w| w.edit("closes #12", "2026-12-18T17:00:01Z"));
    let doc = asked(&rig, "b").await;
    assert_eq!(seen(&doc), high(41, 242));
    // The owner's removal is on record, and the label is still seen after it.
    rig.world(|w| {
        let row = event(340, false, "risk-high", DATE, owner());
        w.item(41).timeline.push(row);
    });
    let doc = asked(&rig, "c").await;
    assert_eq!(seen(&doc), high(41, 341));
    rig.world(|w| {
        w.item(41).labels.clear();
        w.edit("closes #12 and closes #41", "2026-12-18T17:00:02Z");
    });
    let doc = asked(&rig, "d").await;
    assert_eq!(
        (state(&doc, 41), seen(&doc)),
        (json!("unknown"), high(41, 341))
    );
}

#[tokio::test(start_paused = true)]
async fn a_label_that_an_event_shows_before_the_attempt_finds_the_issue_is_remembered() {
    let mut world = World::new();
    world.edit("", DATE);
    let rig = Rig::unbound(world).await.restarted().await;
    rig.idle().await;
    rig.world(|w| w.comments = vec![json!({"id":9,"body":"closes #41"})]);
    let begun = rig.bus.gate(&format!("wrote:{DOC}"));
    rig.ingress.docs.risk.read_asked("alpha", 40, "a");
    begun.reached().await;
    // The event comes and ends, and the forge shows no label after it.
    let hub = rig.bus.connect(ROLE);
    let issue = risk::Subject::Issue(41);
    let names = [json!("risk-high")];
    let event = rig
        .ingress
        .docs
        .risk
        .before(&hub, "alpha", issue, &names)
        .await;
    drop(event.unwrap());
    begun.open();
    let mut rig = rig;
    for _ in 0..2 {
        rig.idle().await;
        let doc = rig.doc().await.unwrap().value;
        assert_eq!(
            (state(&doc, 41), seen(&doc)),
            (json!("unknown"), high(41, 242))
        );
        rig = rig.restarted().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_record_of_a_closing_issue_that_could_not_be_looked_up_is_remembered() {
    // The issue itself is not read, or its closing action cannot be told.
    for (down, malformed) in [(true, false), (false, true)] {
        let rig = Rig::new().await;
        rig.idle().await;
        rig.world(|w| {
            let row = event(335, false, "risk-high", DATE, dev());
            w.item(41).timeline.push(row);
            if malformed {
                let row = json!({"id":336,"type":"pull_ref","ref_action":"closes"});
                w.item(41).timeline.push(row);
            }
            if down {
                w.down = vec!["alpha/issues/41"];
            }
            // After the closing set is read, the records are gone.
            w.at("issues/40/labels", 1, |w| w.item(41).timeline.truncate(1));
        });
        let doc = asked(&rig, "a").await;
        let closing = &doc["read"]["closing"];
        if down {
            let references = closing["references"].as_array().unwrap();
            let one = references.iter().find(|r| r["named"]["number"] == 41);
            assert_eq!(one.unwrap()["is"], "unknown");
        } else {
            assert_eq!(closing["state"], "unknown");
        }
        assert_eq!(seen(&doc), high(41, 335), "{down}");
        rig.world(|w| w.down.clear());
        let rig = rig.restarted().await;
        let doc = asked(&rig, "b").await;
        assert_eq!(state(&doc, 41), "unknown", "{down}");
        assert_eq!(seen(&doc), high(41, 335), "{down}");
    }
}
