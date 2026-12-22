//! `seen`: no label that was on a subject is forgotten before the history
//! accounts for it.
use super::*;

const PAGE: &str = "issues/41/timeline?limit=50";

fn high(from: Option<u64>) -> Vec<(u64, String, Option<u64>)> {
    vec![(41, "Risk-High".into(), from)]
}

fn set(rig: &Rig, labels: &[&str]) {
    let labels = labels.iter().map(|l| (*l).to_owned()).collect();
    rig.world(|w| w.item(41).labels = labels);
}

// Any change of the pull request begins an attempt, with no event of 41.
async fn again(rig: &Rig) -> Value {
    rig.world(|w| {
        let n = w.calls.len();
        w.edit(&format!("closes #12 and closes #41, {n}"), DATE);
    });
    rig.hook("pull_request", "edited", 40).await;
    rig.current().await
}

fn history(doc: &Value) -> Value {
    subject(&doc["read"], HERE, 41)["transitions"]["state"].clone()
}

#[tokio::test(start_paused = true)]
async fn a_label_that_only_a_partial_read_saw_outlives_later_reads_and_restarts() {
    let mut rig = Rig::new().await;
    let whole = rig.read().await;
    set(&rig, &["Risk-High"]);
    // The closing set is read from the same history, so it breaks after that.
    rig.world(|w| w.at("issues/41/labels", 1, |w| w.down = vec![PAGE]));
    let partial = again(&rig).await;
    assert_eq!(history(&partial), "unknown");
    assert_eq!(seen(&partial), high(None));
    set(&rig, &[]);
    rig.world(|w| w.down.clear());
    for _ in 0..3 {
        let doc = again(&rig).await;
        assert_eq!((history(&doc), seen(&doc)), (json!("unknown"), high(None)));
        assert_eq!(doc["read"]["complete"], false);
        assert_eq!(doc["kept"], whole);
        rig = rig.restarted().await;
        let begun = rig.doc().await.unwrap().value;
        assert_eq!(
            (&begun["state"], seen(&begun)),
            (&json!("refreshing"), high(None))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_removal_older_than_the_sighting_does_not_account_for_it() {
    let rig = Rig::new().await;
    rig.world(|w| {
        let row = event(340, false, "Risk-High", DATE, owner());
        w.item(41).timeline.push(row);
    });
    let cleared = again(&rig).await;
    assert_eq!(cleared["read"]["complete"], true);
    // The owner's removal is not kept, since it clears the label.
    assert!(cleared.get("seen").is_none());
    // It is there again with no record of that, and then gone.
    set(&rig, &["risk-high"]);
    let doc = again(&rig).await;
    assert_eq!(history(&doc), "unknown");
    let from = vec![(41, "risk-high".to_owned(), Some(341))];
    assert_eq!(seen(&doc), from);
    set(&rig, &[]);
    let doc = again(&rig).await;
    assert_eq!(
        (history(&doc), seen(&doc)),
        (json!("unknown"), from.clone())
    );
    let rig = rig.restarted().await;
    let doc = rig.current().await;
    assert_eq!((history(&doc), seen(&doc)), (json!("unknown"), from));
    rig.world(|w| {
        let row = event(341, false, "risk-high", DATE, dev());
        w.item(41).timeline.push(row);
    });
    let doc = again(&rig).await;
    assert_eq!(doc["read"]["complete"], true);
    assert!(doc.get("seen").is_none());
}

#[tokio::test(start_paused = true)]
async fn a_history_that_lost_a_record_does_not_account_for_the_label() {
    // On the issue, or removed by another than the owner.
    for present in [true, false] {
        let rig = Rig::new().await;
        rig.world(|w| {
            let rows = [
                event(330, true, "Risk-High", "2026-12-18T16:00:00Z", dev()),
                event(335, present, "Risk-High", DATE, dev()),
            ];
            w.item(41).timeline.extend(rows);
        });
        if present {
            set(&rig, &["Risk-High"]);
        }
        let doc = again(&rig).await;
        assert_eq!(doc["read"]["complete"], true);
        set(&rig, &[]);
        rig.world(|w| {
            w.item(41).timeline.truncate(1);
            let row = event(331, false, "Risk-High", DATE, owner());
            w.item(41).timeline.push(row);
        });
        let doc = again(&rig).await;
        assert_eq!(
            (history(&doc), seen(&doc)),
            (json!("unknown"), high(Some(335)))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn the_document_says_what_an_event_shows_before_the_event_is_published() {
    let rig = Rig::new().await;
    rig.world(|w| {
        let row = event(340, false, "Risk-High", DATE, owner());
        w.item(41).timeline.push(row);
    });
    assert_eq!(again(&rig).await["read"]["complete"], true);
    let events = || rig.bus.stored().len();
    let before = events();
    let wrote = rig.bus.gate(&format!("wrote:{DOC}"));
    // The hook is late: the label is gone by the time of the attempt.
    set(&rig, &["Risk-High"]);
    rig.world(|w| w.at("issues/41/labels", 1, |w| w.item(41).labels.clear()));
    let hook = rig.hook("issues", "label_updated", 41);
    let ((), ()) = tokio::join!(hook, async {
        wrote.reached().await;
        let doc = rig.doc().await.unwrap().value;
        assert_eq!(
            (&doc["state"], seen(&doc)),
            (&json!("refreshing"), high(None))
        );
        assert_eq!(doc["refreshing"]["causes"], json!(["event"]));
        assert_eq!(events(), before);
        wrote.open();
    });
    assert!(events() > before);
    // Any record of the label accounts for a late hook.
    let doc = rig.current().await;
    assert_eq!(doc["read"]["complete"], true);
    assert!(doc.get("seen").is_none());
}

#[tokio::test(start_paused = true)]
async fn a_label_of_the_pull_request_itself_is_remembered_from_its_first_event() {
    let mut world = World::new();
    world.item(40).labels = vec!["risk-high".into()];
    world.pull["labels"] = json!([{"id":1,"name":"risk-high"}]);
    let rig = Rig::unbound(world).await;
    let row = vec![(40, "risk-high".to_owned(), None)];
    let doc = rig.doc().await.unwrap().value;
    valid("doc.forge.risk.v1", &doc);
    assert_eq!(
        (&doc["state"], seen(&doc)),
        (&json!("refreshing"), row.clone())
    );
    rig.world(|w| {
        w.item(40).labels.clear();
        w.pull["labels"] = json!([]);
    });
    let rig = rig.restarted().await;
    let doc = rig.current().await;
    assert_eq!(seen(&doc), row);
    assert_eq!(doc["read"]["complete"], false);
}

#[tokio::test(start_paused = true)]
async fn an_attempt_without_a_result_leaves_what_it_saw() {
    type Break = fn(&mut World);
    let cases: [(&str, Break); 3] = [
        ("moved", |w| {
            w.item(41).labels.clear();
            w.edit("closes #12, closes #41", "2026-12-18T17:00:09Z");
        }),
        ("not read", |w| {
            w.item(41).labels.clear();
            w.down = vec!["pulls/40"];
        }),
        ("closed", |w| {
            w.item(41).labels.clear();
            w.pull["state"] = json!("closed");
        }),
    ];
    for (what, change) in cases {
        let rig = Rig::new().await;
        rig.read().await;
        set(&rig, &["Risk-High"]);
        // After the last label read, and before the last look at the pull request.
        rig.world(|w| {
            w.at("issues/41/labels", 2, move |w| w.at("pulls/40", 1, change));
        });
        let msg = rig.request("ask-1", HEAD, json!({"by":"opened"}));
        let reply = rig.ask(&msg).await;
        let doc = rig.doc().await.unwrap().value;
        assert_eq!(seen(&doc), high(None), "{what}");
        if what == "moved" {
            assert_eq!(reply.state, ReplyState::Done);
            assert_eq!(history(&doc), "unknown");
        } else {
            assert_eq!(reply.state, ReplyState::Refused);
            assert_eq!(doc["state"], "refreshing");
            assert_eq!(doc["read"]["complete"], true);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_row_stays_while_its_subject_is_not_in_the_set_and_follows_a_move() {
    let rig = Rig::new().await;
    set(&rig, &["Risk-High"]);
    again(&rig).await;
    // The set loses 41, and with it the label and its history.
    set(&rig, &[]);
    for i in 1..3 {
        rig.world(|w| w.edit("closes #12", &format!("2026-12-18T17:00:0{i}Z")));
        rig.hook("pull_request", "edited", 40).await;
        let doc = rig.current().await;
        assert_eq!(doc["read"]["complete"], true);
        assert_eq!(seen(&doc), high(None));
    }
    let doc = again(&rig).await;
    assert_eq!((history(&doc), seen(&doc)), (json!("unknown"), high(None)));
    // Twice, to a repository and on to another.
    for (to, number) in [("owner/tools", 5), ("owner/more", 6)] {
        rig.world(|w| {
            let mut there = w.items[&(HERE.to_owned(), 41)].clone();
            there.moved = None;
            w.items.insert((to.into(), number), there);
            w.item(41).moved = Some((to.into(), number));
        });
        let doc = again(&rig).await;
        let row = &doc["seen"]["labels"];
        assert_eq!(
            *row,
            json!([{"full_repo":to,"number":number,"label":"Risk-High"}])
        );
        let there = subject(&doc["read"], to, number);
        assert_eq!(there["transitions"]["state"], "unknown");
    }
}

#[tokio::test(start_paused = true)]
async fn a_binding_during_an_attempt_is_remembered_too() {
    let rig = Rig::new().await;
    rig.read().await;
    rig.world(|w| {
        w.items.insert((HERE.into(), 70), Item::default());
    });
    let commit = {
        let begin = rig.bus.gate(&format!("put:{DOC}"));
        rig.world(|w| w.edit("closes #12", "2026-12-18T17:00:01Z"));
        rig.hook("pull_request", "edited", 40).await;
        begin.reached().await;
        let commit = rig.bus.gate(&format!("put:{DOC}"));
        begin.open();
        commit.reached().await;
        commit
    };
    rig.ingress.risk.bound("alpha", 40, 70);
    let next = rig.bus.gate(&format!("put:{DOC}"));
    commit.open();
    next.reached().await;
    let names = [json!("risk-high")];
    let hub = rig.bus.connect(ROLE);
    let shown = rig.ingress.risk.remember(&hub, "alpha", 70, false, &names);
    shown.await.unwrap();
    next.open();
    let row = vec![(70, "risk-high".to_owned(), None)];
    let doc = rig.when(|v| v["state"] == "read" && v["read"]["task"]["to"]["number"] == 70);
    assert_eq!(seen(&doc.await.value), row);
}

#[tokio::test(start_paused = true)]
async fn the_scan_at_the_start_remembers_what_it_publishes() {
    let rig = Rig::new().await;
    rig.read().await;
    rig.work.abort();
    // It comes while the adaptor is down, and is gone after the scan.
    set(&rig, &["Risk-High"]);
    let ingress = service(&rig.bus, &rig.world);
    risk::load(&ingress).await.unwrap();
    ingress.reconcile().await.unwrap();
    let doc = rig.doc().await.unwrap().value;
    assert_eq!(
        (&doc["state"], seen(&doc)),
        (&json!("refreshing"), high(None))
    );
    set(&rig, &[]);
    let rig = rig.restarted().await;
    let doc = rig.current().await;
    assert_eq!((history(&doc), seen(&doc)), (json!("unknown"), high(None)));
}
