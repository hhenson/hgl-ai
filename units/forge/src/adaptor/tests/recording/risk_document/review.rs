//! What another change, a late answer or a failed read must not hide.
use super::*;

const LATER: &str = "2026-12-18T17:00:01Z";

fn state(doc: &Value, number: u64) -> Value {
    subject(&doc["read"], HERE, number)["transitions"]["state"].clone()
}

fn set(rig: &Rig, number: u64, labels: &[&str]) {
    let labels = labels.iter().map(|l| (*l).to_owned()).collect();
    rig.world(|w| w.item(number).labels = labels);
}

// An attempt that no event began.
pub(super) async fn asked(rig: &Rig, id: &str) -> Value {
    rig.idle().await;
    rig.ingress.docs.risk.read_asked("alpha", 40, id);
    let asks = json!([id]);
    let doc = rig.when(|v| v["state"] == "read" && v["read"]["refresh"]["asks"] == asks);
    doc.await.value
}

fn events(rig: &Rig) -> usize {
    let stored = rig.bus.stored();
    stored.iter().filter(|m| m.place.stream == "EVT").count()
}

#[tokio::test(start_paused = true)]
async fn a_label_with_an_empty_history_keeps_the_place_of_the_earlier_removal() {
    let rig = Rig::new().await;
    let removal = || event(340, false, "risk-high", DATE, owner());
    rig.world(|w| w.item(41).timeline.push(removal()));
    assert_eq!(asked(&rig, "a").await["read"]["complete"], true);
    // It is there again, and the history has lost the removal.
    set(&rig, 41, &["risk-high"]);
    rig.world(|w| _ = w.item(41).timeline.pop());
    let doc = asked(&rig, "b").await;
    let row = [(41, "risk-high".to_owned(), Some(341))];
    assert_eq!(
        (state(&doc, 41), seen(&doc)),
        (json!("unknown"), row.to_vec())
    );
    // The old removal is back, and does not clear the later sighting.
    set(&rig, 41, &[]);
    rig.world(|w| w.item(41).timeline.push(removal()));
    let mut rig = rig;
    for id in ["c", "d"] {
        let doc = asked(&rig, id).await;
        assert_eq!(
            (state(&doc, 41), seen(&doc)),
            (json!("unknown"), row.to_vec())
        );
        rig = rig.restarted().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_label_that_only_the_issue_or_the_pull_request_itself_shows_is_remembered() {
    // Gone at the first read of the labels alone, in an attempt that ends well
    // or not.
    for number in [12, 41, 40] {
        for ends in [true, false] {
            let rig = Rig::new().await;
            rig.idle().await;
            set(&rig, number, &["Risk-High"]);
            rig.world(|w| {
                w.pull["labels"] = json!([]);
                if number == 40 {
                    w.pull["labels"] = json!([{"id":1,"name":"Risk-High"}]);
                }
                let labels = match number {
                    12 => "issues/12/labels",
                    40 => "issues/40/labels",
                    _ => "issues/41/labels",
                };
                w.at(labels, 1, move |w| {
                    w.item(number).labels.clear();
                    w.pull["labels"] = json!([]);
                    if !ends {
                        w.at("pulls/40", 1, |w| w.down = vec!["pulls/40"]);
                    }
                });
            });
            rig.ingress.docs.risk.read_asked("alpha", 40, "a");
            rig.idle().await;
            let doc = rig.doc().await.unwrap().value;
            // One more than the last id in its history.
            let from = match number {
                12 => 213,
                40 => 82,
                _ => 242,
            };
            let row = vec![(number, "Risk-High".to_owned(), Some(from))];
            assert_eq!(seen(&doc), row, "{number} {ends}");
            rig.world(|w| w.down.clear());
            let doc = rig.restarted().await.current().await;
            assert_eq!((state(&doc, number), seen(&doc)), (json!("unknown"), row));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn the_first_label_of_a_bound_task_is_kept_before_there_is_a_document() {
    let mut rig = Rig::quiet(World::new());
    bind(&rig.bus, 40, 12).await;
    risk::load(&rig.ingress).await.unwrap();
    assert!(rig.doc().await.is_none());
    set(&rig, 12, &["risk-high"]);
    rig.hook("issues", "label_updated", 12).await;
    let row = vec![(12, "risk-high".to_owned(), None)];
    let doc = rig.doc().await.unwrap().value;
    assert_eq!(
        (&doc["state"], seen(&doc)),
        (&json!("refreshing"), row.clone())
    );
    set(&rig, 12, &[]);
    rig = rig.restarted().await;
    let doc = rig.current().await;
    let row = vec![(12, "risk-high".to_owned(), Some(213))];
    assert_eq!((state(&doc, 12), seen(&doc)), (json!("unknown"), row));
}

#[tokio::test(start_paused = true)]
async fn a_pull_request_that_is_not_found_is_not_closed() {
    let rig = Rig::unbound(World::new()).await;
    set(&rig, 41, &["risk-high"]);
    let rig = rig.restarted().await;
    let doc = rig.current().await;
    rig.world(|w| w.missing = vec!["pulls/40"]);
    let reply = rig
        .ask(&rig.request("ask-1", HEAD, json!({"by":"opened"})))
        .await;
    assert_eq!(reply.state, ReplyState::Refused);
    let kept = rig.doc().await.unwrap().value;
    assert_eq!(
        (&kept["state"], &kept["read"]),
        (&json!("refreshing"), &doc["read"])
    );
    set(&rig, 41, &[]);
    rig.world(|w| w.missing.clear());
    let doc = asked(&rig, "b").await;
    assert_eq!(state(&doc, 41), "unknown");
    assert_eq!(seen(&doc), [(41, "risk-high".to_owned(), Some(242))]);
}

#[tokio::test(start_paused = true)]
async fn a_binding_during_a_read_that_was_asked_for_is_in_its_answer() {
    // While the commit waits, and after it is written.
    for written in [false, true] {
        let rig = Rig::unbound(World::new()).await.restarted().await;
        rig.idle().await;
        set(&rig, 12, &["risk-high"]);
        let begin = rig.bus.gate(&format!("put:{DOC}"));
        let msg = rig.request("ask-1", HEAD, json!({"by":"opened"}));
        let (reply, ()) = tokio::join!(rig.ask(&msg), async {
            begin.reached().await;
            let point = if written { "wrote" } else { "put" };
            let commit = rig.bus.gate(&format!("{point}:{DOC}"));
            begin.open();
            if written {
                // The first is of `refreshing`.
                commit.reached().await;
                let next = rig.bus.gate(&format!("{point}:{DOC}"));
                commit.open();
                next.reached().await;
                bound(&rig).await;
                next.open();
            } else {
                commit.reached().await;
                bound(&rig).await;
                commit.open();
            }
        });
        assert_eq!(reply.state, ReplyState::Done);
        let doc = rig.doc().await.unwrap();
        assert_eq!(reply.value.unwrap()["revision"], doc.revision.0);
        let read = &doc.value["read"];
        assert_eq!(read["task"]["to"]["number"], 12, "{written}");
        let task = subject(read, HERE, 12);
        assert_eq!(task["labels"]["names"], json!(["risk-high"]));
        assert_eq!(read["refresh"]["asks"], json!(["ask-1"]));
    }
}

async fn bound(rig: &Rig) {
    let hub = rig.bus.connect(ROLE);
    let binding = rig
        .ingress
        .docs
        .risk
        .bind(&hub, "alpha", 40, 12)
        .await
        .unwrap();
    assert!(binding.is_some());
    bind(&rig.bus, 40, 12).await;
}

#[tokio::test(start_paused = true)]
async fn a_binding_is_told_by_the_full_name_of_its_repository() {
    let rig = Rig::unbound(World::new()).await;
    // The same bare name, of another owner.
    let intent = json!({"repository":"Other/alpha","issue":12,"branch":"work","base":"main",
        "writer_id":7,"marker":"m","pr":40});
    let hub = rig.bus.connect(ROLE);
    hub.doc_create("doc.forge.binding.other", intent)
        .await
        .unwrap();
    let doc = rig.restarted().await.current().await;
    assert_eq!(doc["read"]["task"], Value::Null);
}

#[tokio::test(start_paused = true)]
async fn a_comment_that_can_name_an_issue_makes_the_document_old() {
    let mut world = World::new();
    world.edit("", DATE);
    let rig = Rig::unbound(world).await.restarted().await;
    let set = |doc: &Value| {
        doc["read"]["closing"]["references"]
            .as_array()
            .unwrap()
            .len()
    };
    assert_eq!(set(&rig.current().await), 0);
    let row = |body: &str| {
        json!({"id":9,"body":body,"updated_at":DATE,"created_at":DATE,
            "user":{"id":21,"login":"dev-1"},"html_url":"https://forge.example/c/9"})
    };
    let deliver = async |event: &str, action: &str, comments: Vec<Value>| {
        let comment = comments.first().cloned().unwrap_or(json!({"id":9}));
        rig.world(|w| match event {
            "issue_comment" => w.comments = comments,
            _ => w.reviews = vec![comments],
        });
        let payload = if event == "issue_comment" {
            json!({"action":action,"issue":{"number":40},"is_pull":true,"comment":comment,
                "sender":{"id":21}})
        } else {
            let pull = rig.world(|w| w.pull.clone());
            json!({"action":action,"pull_request":pull,"comment":comment,"sender":{"id":21}})
        };
        let before = rig.doc().await.unwrap().value["read"]["refresh"]["id"].clone();
        delivery(&rig.ingress, signed(event, payload))
            .await
            .unwrap();
        rig.idle().await;
        let doc = rig.doc().await.unwrap().value;
        assert_eq!(doc["state"], "read");
        assert_ne!(doc["read"]["refresh"]["id"], before, "{event} {action}");
        set(&doc)
    };
    for event in ["issue_comment", "pull_request_review_comment"] {
        assert_eq!(deliver(event, "created", vec![row("Closes #41")]).await, 1);
        assert_eq!(deliver(event, "edited", vec![row("See 41")]).await, 0);
        assert_eq!(deliver(event, "edited", vec![row("Closes #41")]).await, 1);
        assert_eq!(deliver(event, "deleted", vec![]).await, 0);
    }
}

#[tokio::test(start_paused = true)]
async fn a_comment_without_its_text_is_not_an_empty_one() {
    for inline in [false, true] {
        for (body, known) in [(None, "unknown"), (Some(Value::Null), "known")] {
            let mut world = World::new();
            world.edit("", DATE);
            let mut row = json!({"id":9});
            if let Some(body) = body {
                row["body"] = body;
            }
            match inline {
                true => world.reviews = vec![vec![row]],
                false => world.comments = vec![row],
            }
            let rig = Rig::unbound(world).await.restarted().await;
            let read = rig.read().await;
            assert_eq!(read["closing"]["state"], known, "{inline}");
            assert_eq!(read["complete"], known == "known");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_reference_that_left_the_set_still_leads_its_rows_to_where_it_moved() {
    // Where the first place still answers, and where it leads on itself.
    for leads_on in [false, true] {
        let mut world = World::new();
        let there = Item {
            labels: vec!["risk-high".into()],
            timeline: vec![closes(253)],
            ..Item::default()
        };
        world.items.insert(("owner/tools".into(), 5), there);
        world.item(41).moved = Some(("owner/tools".into(), 5));
        world.item(41).labels = vec!["risk-high".into()];
        let rig = Rig::unbound(world).await.restarted().await;
        let doc = rig.current().await;
        let tools = subject(&doc["read"], "owner/tools", 5);
        assert_eq!(tools["labels"]["names"], json!(["risk-high"]));
        rig.world(|w| w.edit("", LATER));
        assert_eq!(asked(&rig, "a").await["read"]["complete"], true);
        let rig = rig.restarted().await;
        rig.world(|w| {
            w.items.insert(("owner/more".into(), 6), Item::default());
            let to = Some(("owner/more".to_owned(), 6));
            w.item(41).labels.clear();
            let tools = w.items.get_mut(&("owner/tools".to_owned(), 5)).unwrap();
            tools.labels.clear();
            if leads_on {
                tools.moved = to;
                w.edit("closes owner/more#6", LATER);
                let item = w.items.get_mut(&("owner/more".to_owned(), 6)).unwrap();
                item.timeline = vec![closes(254)];
            } else {
                w.item(41).moved = to;
                w.edit("closes #41", LATER);
            }
        });
        let doc = asked(&rig, "b").await;
        let more = subject(&doc["read"], "owner/more", 6);
        assert_eq!(more["transitions"]["state"], "unknown", "{leads_on}");
        // Each place has the order of its own timeline. Where the old one
        // answers as itself, what was seen there stays too.
        let row = |number, from| (number, "risk-high".to_owned(), Some(from));
        let rows = match leads_on {
            true => vec![row(6, 255)],
            false => vec![row(6, 1), row(5, 254)],
        };
        assert_eq!(seen(&doc), rows);
        assert_eq!(doc["seen"]["labels"][0]["full_repo"], "owner/more");
    }
}

#[tokio::test(start_paused = true)]
async fn labels_that_only_unicode_takes_for_one_are_two() {
    // The second has U+212A, which a Unicode lower case turns into a `k`.
    let other = "ris\u{212a}-high";
    let mut world = World::new();
    world.item(41).timeline.extend([
        event(301, false, "risk-high", "2026-12-18T16:00:00Z", dev()),
        event(302, false, other, DATE, owner()),
    ]);
    let rig = Rig::unbound(world).await.restarted().await;
    let read = rig.read().await;
    let row = subject(&read, HERE, 41);
    let latest = row["transitions"]["latest"].as_array().unwrap();
    let found = |label: &str| latest.iter().find(|t| t["label"] == label).unwrap()["id"].clone();
    assert_eq!((found("risk-high"), found(other)), (json!(301), json!(302)));
    // One of them is gone without a record, and the other has none to give.
    set(&rig, 41, &[other]);
    rig.world(|w| _ = w.item(41).timeline.pop());
    asked(&rig, "a").await;
    set(&rig, 41, &[]);
    let doc = asked(&rig, "b").await;
    assert_eq!(state(&doc, 41), "unknown");
    assert!(seen(&doc).iter().any(|(_, label, _)| label == other));
}

#[tokio::test(start_paused = true)]
async fn an_event_is_published_only_once_its_document_is_not_current() {
    let rig = Rig::new().await;
    let msg = rig.request("ask-1", HEAD, json!({"by":"opened"}));
    rig.idle().await;
    assert_eq!(rig.ask(&msg).await.state, ReplyState::Done);
    let proved = rig.doc().await.unwrap();
    let before = events(&rig);
    let fence = rig.bus.gate(&format!("put:{DOC}"));
    rig.world(|w| w.edit("closes #12", LATER));
    tokio::join!(rig.hook("pull_request", "edited", 40), async {
        fence.reached().await;
        assert_eq!(events(&rig), before);
        assert_eq!(rig.doc().await.unwrap().revision, proved.revision);
        fence.open();
    });
    assert!(events(&rig) > before);
    // The hub does not take the write, so there is no event.
    rig.idle().await;
    let before = events(&rig);
    rig.world(|w| w.edit("closes #41", "2026-12-18T17:00:02Z"));
    rig.bus.cut(DOC, 0);
    let pull = rig.world(|w| w.pull.clone());
    let edit = json!({"action":"edited","pull_request":pull,"sender":{"id":7}});
    let failed = delivery(&rig.ingress, signed("pull_request", edit.clone())).await;
    assert_eq!(failed, Err(StatusCode::SERVICE_UNAVAILABLE));
    assert_eq!(events(&rig), before);
    // The delivery comes again.
    delivery(&rig.ingress, signed("pull_request", edit))
        .await
        .unwrap();
    assert!(events(&rig) > before);
    let doc = rig.current().await;
    assert_eq!(
        doc["read"]["closing"]["references"][0]["named"]["number"],
        41
    );
}

#[tokio::test(start_paused = true)]
async fn nothing_is_committed_while_an_event_is_on_its_way() {
    let rig = Rig::new().await;
    rig.idle().await;
    let begin = rig.bus.gate(&format!("put:{DOC}"));
    let msg = rig.request("ask-1", HEAD, json!({"by":"opened"}));
    let (reply, place) = tokio::join!(rig.ask(&msg), async {
        begin.reached().await;
        let commit = rig.bus.gate(&format!("put:{DOC}"));
        begin.open();
        commit.reached().await;
        rig.world(|w| w.edit("closes #12", LATER));
        rig.hook("pull_request", "edited", 40).await;
        let place = rig.bus.connect(ROLE).events_tail().await.unwrap().seq;
        commit.open();
        place
    });
    assert_eq!(reply.state, ReplyState::Done);
    let doc = rig.doc().await.unwrap();
    assert_eq!(reply.value.unwrap()["revision"], doc.revision.0);
    assert_eq!(doc.value["read"]["refresh"]["through"], place);
    assert_eq!(numbers(&doc.value["read"]).len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_pull_request_of_another_repository_is_no_evidence() {
    let rig = Rig::new().await;
    let whole = rig.read().await;
    for (id, name) in [("a", json!("Other/alpha")), ("b", Value::Null)] {
        rig.world(|w| w.pull["base"]["repo"]["full_name"] = name);
        let msg = rig.request(id, HEAD, json!({"by":"opened"}));
        assert_eq!(rig.ask(&msg).await.state, ReplyState::Refused);
        let doc = rig.doc().await.unwrap().value;
        assert_eq!(
            (&doc["state"], &doc["read"]),
            (&json!("refreshing"), &whole)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_discarded_attempt_leaves_the_history_that_clears_nothing() {
    let rig = Rig::new().await;
    rig.idle().await;
    rig.world(|w| {
        let row = event(335, false, "risk-high", DATE, dev());
        w.item(41).timeline.push(row);
        // The pull request moves, and the record is not there any more.
        w.at("issues/41/labels", 2, |w| {
            w.item(41).timeline.pop();
            w.edit("closes #12, closes #41", LATER);
        });
    });
    let doc = asked(&rig, "a").await;
    let row = vec![(41, "risk-high".to_owned(), Some(335))];
    assert_eq!((state(&doc, 41), seen(&doc)), (json!("unknown"), row));
}

#[tokio::test(start_paused = true)]
async fn the_attempt_after_a_push_begins_once_its_place_is_saved() {
    // The place is saved with the event, or by the start after a stop.
    for stops in [false, true] {
        let mut rig = Rig::new().await;
        rig.idle().await;
        rig.world(|w| {
            w.item(40).timeline.push(push(82, OTHER));
            w.pull["head"]["sha"] = json!(OTHER);
            w.pull["updated_at"] = json!(LATER);
        });
        let about = ("alpha", Option::<u64>::None, Some(40u64), "open");
        let cursor = format!("doc.forge.last.{}", crate::fact::digest(&about));
        let save = rig.bus.gate(&format!("put:{cursor}"));
        let hook = rig.hook("pull_request", "synchronized", 40);
        let story = async {
            save.reached().await;
            let reads = rig.world(|w| w.calls.len());
            let begun = rig.doc().await.unwrap();
            assert_eq!(begun.value["state"], "refreshing");
            let mut waits = rig.ingress.docs.risk.waits.subscribe();
            rig.ingress.docs.risk.read_asked("alpha", 40, "early");
            // The worker looks, and the document is held.
            waits.changed().await.unwrap();
            assert_eq!(rig.world(|w| w.calls.len()), reads);
            assert_eq!(rig.doc().await.unwrap().revision, begun.revision);
        };
        if stops {
            tokio::select! { () = hook => unreachable!(), () = story => () };
            save.open();
            rig = rig.restarted().await;
        } else {
            tokio::join!(hook, async {
                story.await;
                save.open();
            });
        }
        rig.idle().await;
        let doc = rig.doc().await.unwrap().value;
        assert_eq!(doc["read"]["head"], OTHER);
        assert_eq!(
            doc["read"]["visit"],
            json!({"by":"push","push":82}),
            "{stops}"
        );
        assert_eq!(doc["read"]["complete"], true);
    }
}

#[tokio::test(start_paused = true)]
async fn a_binding_of_a_closed_pull_request_is_not_read() {
    let rig = Rig::new().await;
    for (pr, issue) in [(30, 41), (31, 70)] {
        bind(&rig.bus, pr, issue).await;
    }
    rig.world(|w| _ = w.items.insert((HERE.into(), 70), Item::default()));
    // The scripted forge has no answer for 30 and 31.
    let rig = rig.restarted().await;
    for issue in [70, 41] {
        rig.hook("issues", "opened", issue).await;
        rig.idle().await;
    }
    let hub = rig.bus.connect(ROLE);
    assert_eq!(hub.doc_keys("doc.forge.risk.").await.unwrap(), [DOC]);
}

#[tokio::test(start_paused = true)]
async fn an_event_of_an_issue_that_an_attempt_is_about_to_find_is_waited_for() {
    let mut world = World::new();
    world.edit("", DATE);
    let rig = Rig::unbound(world).await.restarted().await;
    rig.idle().await;
    let before = rig.doc().await.unwrap().revision;
    // The event is on its way, and no document names the issue yet.
    let hub = rig.bus.connect(ROLE);
    let issue = risk::Subject::Issue(41);
    let names = [json!("risk-high")];
    let event = rig
        .ingress
        .docs
        .risk
        .before(&hub, "alpha", issue, &names)
        .await;
    assert_eq!(rig.doc().await.unwrap().revision, before);
    rig.world(|w| w.comments = vec![json!({"id":9,"body":"closes #41"})]);
    let mut reads = rig.world(|w| w.reads.subscribe());
    rig.ingress.docs.risk.read_asked("alpha", 40, "a");
    let found = reads.wait_for(|path| path.ends_with("alpha/issues/41"));
    drop(found.await.unwrap());
    let doc = rig.doc().await.unwrap();
    assert!(doc.revision > before);
    assert_eq!(doc.value["state"], "refreshing");
    // The attempt goes on after the event, and another one covers it.
    drop(event);
    rig.idle().await;
    let doc = rig.doc().await.unwrap().value;
    assert_eq!(doc["read"]["refresh"]["causes"], json!(["event"]));
    assert_eq!(state(&doc, 41), "known");
}

#[tokio::test(start_paused = true)]
async fn a_binding_that_could_not_hold_the_document_is_not_the_task() {
    let rig = Rig::unbound(World::new()).await.restarted().await;
    rig.idle().await;
    let hub = rig.bus.connect(ROLE);
    rig.bus.cut(DOC, 0);
    let failed = rig.ingress.docs.risk.bind(&hub, "alpha", 40, 12).await;
    assert!(failed.is_err());
    drop(failed);
    let again = rig
        .ingress
        .docs
        .risk
        .bind(&hub, "alpha", 40, 12)
        .await
        .unwrap();
    assert!(again.is_some());
    bind(&rig.bus, 40, 12).await;
    again.unwrap().saved();
    rig.idle().await;
    let doc = rig.doc().await.unwrap().value;
    assert_eq!(doc["read"]["task"]["to"]["number"], 12);
}

#[tokio::test(start_paused = true)]
async fn after_a_row_was_left_out_only_a_later_removal_clears() {
    // A removal by another clears nothing in any case, and is no doubt.
    for (from, owners, state_is) in [
        (Some(341), true, "unknown"),
        (Some(340), true, "known"),
        (None, true, "unknown"),
        (None, false, "known"),
    ] {
        let rig = Rig::new().await;
        rig.idle().await;
        let mut doc = rig.doc().await.unwrap();
        doc.value["seen"] = json!({"labels":[],"whole":false});
        if let Some(from) = from {
            doc.value["seen"]["from"] = json!(from);
        }
        let hub = rig.bus.connect(ROLE);
        hub.doc_update(DOC, doc.value, doc.revision).await.unwrap();
        rig.world(|w| {
            let user = if owners { owner() } else { dev() };
            let row = event(340, false, "risk-high", DATE, user);
            w.item(41).timeline.push(row);
        });
        let doc = asked(&rig, "a").await;
        assert_eq!(state(&doc, 41), state_is, "{from:?} {owners}");
        assert_eq!(doc["seen"]["whole"], false);
        assert_eq!(doc["seen"]["from"].as_u64(), from);
    }
}

#[tokio::test(start_paused = true)]
async fn what_the_new_place_accounts_for_does_not_come_back_from_the_old_one() {
    let rig = Rig::new().await;
    rig.idle().await;
    // Seen where the reference led before, and no history was read there since.
    let mut doc = rig.doc().await.unwrap();
    doc.value["seen"] = json!({"whole":true,"labels":[{"full_repo":"owner/tools","number":5,
        "label":"risk-high","names":[{"full_repo":HERE,"number":41}]}]});
    let hub = rig.bus.connect(ROLE);
    hub.doc_update(DOC, doc.value, doc.revision).await.unwrap();
    let more = ("owner/more".to_owned(), 6);
    rig.world(|w| {
        w.items.insert(more.clone(), Item::default());
        w.item(41).moved = Some(more.clone());
    });
    let state =
        |doc: &Value| subject(&doc["read"], "owner/more", 6)["transitions"]["state"].clone();
    assert_eq!(state(&asked(&rig, "a").await), "unknown");
    rig.world(|w| {
        let there = w.items.get_mut(&more).unwrap();
        there.timeline.extend([
            event(350, true, "risk-high", "2026-12-18T16:00:00Z", dev()),
            event(351, false, "risk-high", DATE, owner()),
        ]);
    });
    for id in ["b", "c"] {
        let doc = asked(&rig, id).await;
        assert_eq!(state(&doc), "known", "{id}");
        assert_eq!(seen(&doc), [(5, "risk-high".to_owned(), None)]);
    }
}

#[tokio::test(start_paused = true)]
async fn the_last_complete_result_does_not_lead_a_reference_back() {
    let mut world = World::new();
    let tools = Item {
        timeline: vec![closes(253)],
        ..Item::default()
    };
    world.items.insert(("owner/tools".into(), 5), tools);
    world.item(41).moved = Some(("owner/tools".into(), 5));
    let rig = Rig::unbound(world).await.restarted().await;
    let doc = asked(&rig, "z").await;
    assert_eq!(doc["read"]["complete"], true);
    rig.idle().await;
    // A webhook showed the label there after that result, and no history was
    // read there since.
    let mut doc = rig.doc().await.unwrap();
    doc.value["seen"] = json!({"whole":true,"labels":[
        {"full_repo":"owner/tools","number":5,"label":"risk-high"}]});
    let hub = rig.bus.connect(ROLE);
    hub.doc_update(DOC, doc.value, doc.revision).await.unwrap();
    let more = ("owner/more".to_owned(), 6);
    rig.world(|w| {
        w.items.insert(more.clone(), Item::default());
        w.item(41).moved = Some(more.clone());
    });
    let state =
        |doc: &Value| subject(&doc["read"], "owner/more", 6)["transitions"]["state"].clone();
    assert_eq!(state(&asked(&rig, "a").await), "unknown");
    rig.world(|w| {
        let there = w.items.get_mut(&more).unwrap();
        there.timeline.extend([
            event(350, true, "risk-high", "2026-12-18T16:00:00Z", dev()),
            event(351, false, "risk-high", DATE, owner()),
        ]);
    });
    // The complete result before the move is still in the document here.
    assert!(!rig.doc().await.unwrap().value["kept"].is_null());
    for id in ["b", "c", "d"] {
        let doc = asked(&rig, id).await;
        assert_eq!(state(&doc), "known", "{id}");
        assert_eq!(doc["read"]["complete"], true, "{id}");
    }
}

const TOOLS: (&str, u64) = ("owner/tools", 5);
const MORE: (&str, u64) = ("owner/more", 6);

fn place((repo, number): (&str, u64)) -> (String, u64) {
    (repo.to_owned(), number)
}

fn history(doc: &Value, (repo, number): (&str, u64)) -> Value {
    subject(&doc["read"], repo, number)["transitions"]["state"].clone()
}

/// The label is added there by another and removed by the owner.
fn added_and_removed(rig: &Rig, to: (&str, u64), id: u64) {
    rig.world(|w| {
        let there = w.items.get_mut(&place(to)).unwrap();
        there.labels.clear();
        there.timeline.extend([
            event(id, true, "risk-high", DATE, dev()),
            event(id + 1, false, "risk-high", DATE, owner()),
        ]);
    });
}

#[tokio::test(start_paused = true)]
async fn an_order_counts_only_on_the_timeline_that_it_came_from() {
    let row = |number, from| (number, "risk-high".to_owned(), Some(from));
    let mut world = World::new();
    let tools = Item {
        labels: vec!["risk-high".into()],
        timeline: vec![closes(241)],
        ..Item::default()
    };
    world.items.insert(place(TOOLS), tools);
    world.items.insert(place(MORE), Item::default());
    world.item(41).moved = Some(place(TOOLS));
    let rig = Rig::unbound(world).await.restarted().await;
    // Made before the label is seen at the first place, with a greater id.
    added_and_removed(&rig, MORE, 299);
    let doc = asked(&rig, "a").await;
    assert_eq!(doc["read"]["complete"], true);
    // The first place answers as itself still.
    rig.world(|w| w.item(41).moved = Some(place(MORE)));
    let doc = asked(&rig, "b").await;
    assert_eq!(history(&doc, MORE), "unknown");
    assert_eq!(seen(&doc), [row(6, 301), row(5, 242)]);
    let rig = rig.restarted().await;
    let doc = asked(&rig, "c").await;
    assert_eq!(history(&doc, MORE), "unknown");
    assert_eq!(seen(&doc), [row(6, 301), row(5, 242)]);
    added_and_removed(&rig, MORE, 350);
    let doc = asked(&rig, "d").await;
    assert_eq!(history(&doc, MORE), "known");
    assert_eq!(seen(&doc), [row(5, 242)]);

    // And back: the label is seen at the second place after the owner removed
    // it at the first one, where the ids are greater.
    added_and_removed(&rig, TOOLS, 399);
    rig.world(|w| {
        let there = w.items.get_mut(&place(MORE)).unwrap();
        there.labels = vec!["risk-high".into()];
        let added = event(360, true, "risk-high", LATER, dev());
        there.timeline.push(added);
    });
    let doc = asked(&rig, "e").await;
    assert_eq!(history(&doc, MORE), "known");
    rig.world(|w| w.item(41).moved = Some(place(TOOLS)));
    let doc = asked(&rig, "f").await;
    assert_eq!(history(&doc, TOOLS), "unknown");
    assert_eq!(seen(&doc), [row(6, 361), row(5, 401)]);
    assert!(risk::missing_label(&doc).unwrap().contains("owner/tools#5"));
    let rig = rig.restarted().await;
    assert_eq!(history(&asked(&rig, "g").await, TOOLS), "unknown");
    added_and_removed(&rig, TOOLS, 410);
    let doc = asked(&rig, "h").await;
    assert_eq!(history(&doc, TOOLS), "known");
    assert_eq!(seen(&doc), [row(6, 361)]);
}

#[tokio::test(start_paused = true)]
async fn a_row_that_was_left_out_has_no_order_where_a_reference_leads_since() {
    for read in [true, false] {
        let rig = Rig::new().await;
        rig.idle().await;
        let mut doc = rig.doc().await.unwrap();
        doc.value["seen"] = json!({"labels":[],"whole":false,"from":242});
        let hub = rig.bus.connect(ROLE);
        hub.doc_update(DOC, doc.value, doc.revision).await.unwrap();
        rig.world(|w| {
            w.items.insert(place(MORE), Item::default());
            w.item(41).moved = Some(place(MORE));
            if !read {
                w.down.push("owner/more/issues/6/timeline?page=0");
            }
        });
        added_and_removed(&rig, MORE, 299);
        let from = read.then_some(301);
        let doc = asked(&rig, "a").await;
        assert_eq!(history(&doc, MORE), "unknown", "{read}");
        assert_eq!(doc["seen"]["from"].as_u64(), from);
        rig.world(|w| w.down.clear());
        let rig = rig.restarted().await;
        let doc = asked(&rig, "b").await;
        assert_eq!(history(&doc, MORE), "unknown", "{read}");
        assert_eq!(doc["seen"]["from"].as_u64(), from);
        added_and_removed(&rig, MORE, 350);
        let doc = asked(&rig, "c").await;
        // With no order at all nothing clears it, as the contract has it.
        let then = if read { "known" } else { "unknown" };
        assert_eq!(history(&doc, MORE), then);
        assert_eq!(doc["seen"]["from"].as_u64(), from);
    }
}

#[tokio::test(start_paused = true)]
async fn a_row_that_comes_along_does_not_make_the_order_there_smaller() {
    let rig = Rig::new().await;
    rig.idle().await;
    let mut doc = rig.doc().await.unwrap();
    doc.value["seen"] = json!({"whole":true,"labels":[
        {"full_repo":"owner/more","number":6,"label":"risk-high","from":341},
        {"full_repo":"owner/tools","number":5,"label":"risk-high","from":100,
            "names":[{"full_repo":HERE,"number":41}]}]});
    let hub = rig.bus.connect(ROLE);
    hub.doc_update(DOC, doc.value, doc.revision).await.unwrap();
    // The forge does not show the owner's removal 340 there now.
    rig.world(|w| {
        let there = Item {
            timeline: vec![closes(241)],
            ..Item::default()
        };
        w.items.insert(place(MORE), there);
        w.item(41).moved = Some(place(MORE));
    });
    let doc = asked(&rig, "a").await;
    let row = |number, from| (number, "risk-high".to_owned(), Some(from));
    assert_eq!(seen(&doc), [row(6, 341), row(5, 100)]);
    added_and_removed(&rig, MORE, 339);
    assert_eq!(history(&asked(&rig, "b").await, MORE), "unknown");
}
