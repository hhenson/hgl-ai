//! When a refresh is made, what it covers and what it answers.
use super::*;

const LATER: &str = "2026-12-18T17:00:01Z";

fn refresh_ids(value: &Value) -> (String, u64) {
    let refresh = &value["read"]["refresh"];
    (
        refresh["id"].as_str().unwrap().to_owned(),
        refresh["through"].as_u64().unwrap(),
    )
}

#[tokio::test(start_paused = true)]
async fn the_forge_is_read_only_after_the_document_says_refreshing() {
    let rig = Rig::new().await;
    rig.read().await;
    let calls = rig.world(|w| w.calls.len());
    // The write of `refreshing` fails: nothing is read, and the last result
    // is current, since nothing changed on the hub.
    rig.bus.cut(DOC, 0);
    let reply = rig
        .ask(&rig.request("ask-1", HEAD, json!({"by":"opened"})))
        .await;
    assert_eq!(reply.state, ReplyState::Refused);
    assert_eq!(rig.world(|w| w.calls.len()), calls);
    // It is made again by itself.
    let before = rig.doc().await.unwrap().revision;
    rig.clock.advance(chrono::Duration::seconds(30));
    let doc = rig.when(|v| v["state"] == "refreshing").await;
    assert!(doc.revision > before);
}

#[tokio::test(start_paused = true)]
async fn an_event_is_published_first_and_the_refresh_after_it_covers_it() {
    let rig = Rig::new().await;
    let first = rig.current().await;
    // An edit at the same head changes the set.
    rig.world(|w| w.edit("closes #12", LATER));
    rig.hook("pull_request", "edited", 40).await;
    let second = rig.current().await;
    assert!(refresh_ids(&second).1 > refresh_ids(&first).1);
    assert_ne!(refresh_ids(&second).0, refresh_ids(&first).0);
    assert_eq!(second["read"]["head"], first["read"]["head"]);
    assert_ne!(second["read"]["revision"], first["read"]["revision"]);
    assert_eq!(second["read"]["refresh"]["causes"], json!(["event"]));
    assert_eq!(numbers(&second["read"]).len(), 2);
    let edits = rig.bus.stored();
    let edit = edits
        .iter()
        .map(|m| m.decode().unwrap())
        .find(|m| m.body["kind"] == "pull-request-edited");
    assert_eq!(edit.unwrap().body["revision"], second["read"]["revision"]);
}

#[tokio::test(start_paused = true)]
async fn a_linked_issue_refreshes_its_pull_request_without_a_push_and_another_does_not() {
    let rig = Rig::new().await;
    rig.world(|w| {
        w.items.insert((HERE.into(), 70), Item::default());
    });
    let first = rig.current().await;
    let before = rig.doc().await.unwrap().revision;
    rig.hook("issues", "opened", 70).await;
    rig.idle().await;
    assert_eq!(rig.doc().await.unwrap().revision, before);
    rig.world(|w| {
        w.item(41).labels = vec!["risk-high".into()];
        let row = event(330, true, "risk-high", DATE, dev());
        w.item(41).timeline.push(row);
    });
    rig.hook("issues", "label_updated", 41).await;
    let second = rig.current().await;
    assert_ne!(refresh_ids(&second).0, refresh_ids(&first).0);
    let row = subject(&second["read"], HERE, 41);
    assert_eq!(row["labels"]["names"], json!(["risk-high"]));
}

#[tokio::test(start_paused = true)]
async fn an_issue_that_changes_while_it_is_read_is_read_again() {
    // An event that shows a label also writes the document. One that shows
    // none does not.
    for (before, after, action) in [
        (vec![], vec!["risk-high".to_owned()], "label_updated"),
        (vec!["risk-high".to_owned()], vec![], "label_cleared"),
    ] {
        let rig = Rig::new().await;
        rig.world(|w| w.item(41).labels = before);
        rig.hook("issues", "label_updated", 41).await;
        rig.current().await;
        // The labels are read, and change before the commit.
        let commit = rig.paused().await;
        rig.world(|w| w.item(41).labels.clone_from(&after));
        rig.hook("issues", action, 41).await;
        commit.open();
        let doc = rig.current().await;
        let row = subject(&doc["read"], HERE, 41);
        assert_eq!(row["labels"]["names"], json!(after));
    }
}

#[tokio::test(start_paused = true)]
async fn what_moved_during_the_read_is_discarded() {
    type Move = fn(&mut World);
    let cases: [(&str, Move); 4] = [
        ("edited", |w| w.edit("closes #12", LATER)),
        ("retargeted", |w| w.pull["base"]["ref"] = json!("next")),
        ("the base moved", |w| w.pull["base"]["sha"] = json!(OTHER)),
        // The head goes to another commit and back: the head is the same, and
        // the stay is not.
        ("away and back", |w| {
            let rows = [push(82, OTHER), push(83, HEAD)];
            w.item(40).timeline.extend(rows);
        }),
    ];
    for (what, change) in cases {
        let rig = Rig::new().await;
        rig.read().await;
        rig.world(|w| w.at("issues/41/labels", 1, change));
        let first = rig.doc().await.unwrap().value;
        let count = || rig.world(|w| w.calls.iter().filter(|c| c.ends_with("pulls/40")).count());
        let before = count();
        let reply = rig
            .ask(&rig.request("ask-1", HEAD, json!({"by":"opened"})))
            .await;
        let doc = rig.current().await;
        // Two attempts, and each reads it at its start and its end.
        assert_eq!(count() - before, 4, "{what}");
        assert_ne!(refresh_ids(&doc).0, refresh_ids(&first).0);
        if what == "away and back" {
            // The push has no event yet, so its number is not claimed either
            // way: the forge's own record gives it.
            assert_eq!(doc["read"]["visit"], json!({"by":"push","push":83}));
            assert_eq!(reply.state, ReplyState::Refused, "{reply:?}");
        } else {
            assert_eq!(reply.state, ReplyState::Done, "{what}: {reply:?}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_later_stay_at_the_head_has_the_number_of_its_push() {
    let rig = Rig::new().await;
    rig.read().await;
    rig.world(|w| {
        w.item(40)
            .timeline
            .extend([push(82, OTHER), push(83, HEAD)])
    });
    let opened = json!({"by":"opened"});
    let reply = rig.ask(&rig.request("ask-1", HEAD, opened)).await;
    assert_eq!(reply.state, ReplyState::Refused, "{reply:?}");
    let reply = rig
        .ask(&rig.request("ask-2", HEAD, json!({"by":"push","push":83})))
        .await;
    assert_eq!(reply.state, ReplyState::Done, "{reply:?}");
    // Without the activity feed the adaptor cannot tell. It says so.
    rig.world(|w| w.down = vec!["feeds?page=1&limit=50"]);
    let reply = rig
        .ask(&rig.request("ask-3", HEAD, json!({"by":"push","push":83})))
        .await;
    assert_eq!(reply.state, ReplyState::Done);
    let doc = rig.doc().await.unwrap().value;
    assert_eq!(doc["read"]["visit"], json!({"by":"unknown"}));
    assert_eq!(doc["read"]["complete"], false);
    assert_eq!(doc["kept"]["visit"], json!({"by":"push","push":83}));
}

#[tokio::test(start_paused = true)]
async fn the_last_complete_result_outlives_failures_and_restarts() {
    let mut rig = Rig::new().await;
    let whole = rig.read().await;
    assert_eq!(whole["complete"], true);
    rig.world(|w| w.down = vec!["issues/41/timeline?limit=50&page=2"]);
    rig.world(|w| w.item(41).timeline.extend([closes(1), closes(2)]));
    rig.world(|w| w.edit("closes #12", LATER));
    // The history of 12 is short: break the labels of the task in its place.
    rig.world(|w| w.down.push("issues/12/labels"));
    for _ in 0..3 {
        rig = rig.restarted().await;
        let doc = rig.current().await;
        assert_eq!(doc["read"]["complete"], false);
        assert_eq!(doc["kept"], whole);
        let row = subject(&doc["read"], HERE, 12);
        assert_eq!(row["labels"]["state"], "unknown");
    }
    rig.world(|w| w.down.clear());
    let rig = rig.restarted().await;
    let doc = rig.when(|v| v["read"]["complete"] == true && v["state"] == "read");
    assert!(doc.await.value.get("kept").is_none());
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_a_refresh_leaves_nothing_current_and_the_start_begins_again() {
    let rig = Rig::new().await;
    let whole = rig.read().await;
    // It stops before the commit.
    rig.world(|w| w.edit("closes #12", LATER));
    let commit = rig.paused().await;
    let cut = rig.doc().await.unwrap().value;
    assert_eq!(cut["state"], "refreshing");
    assert_eq!(cut["read"], whole);
    rig.work.abort();
    commit.open();
    // The events are gone too: the document is made from the forge alone.
    let tail = rig.bus.connect(ROLE).events_tail().await.unwrap().seq;
    for event in rig.bus.stored().iter().filter(|m| m.place.stream == "EVT") {
        rig.bus.remove(&event.place);
    }
    assert!(!rig.bus.stored().iter().any(|m| m.place.stream == "EVT"));
    let ingress = service(&rig.bus, &rig.world);
    risk::load(&ingress).await.unwrap();
    ingress.reconcile().await.unwrap();
    risk::start(&ingress).await.unwrap();
    let begun = rig.doc().await.unwrap().value;
    assert_eq!(begun["state"], "refreshing");
    assert_eq!(begun["refreshing"]["causes"], json!(["start"]));
    assert_ne!(begun["refreshing"]["id"], cut["refreshing"]["id"]);
    assert_eq!(begun["read"], whole);
    let rig = rig.restarted().await;
    let doc = rig.current().await;
    assert_eq!(doc["read"]["refresh"]["causes"], json!(["start"]));
    assert!(doc["read"]["refresh"]["through"].as_u64() >= Some(tail));
    assert_eq!(numbers(&doc["read"]).len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_commit_whose_answer_is_lost_counts_once() {
    let rig = Rig::new().await;
    rig.read().await;
    // The hub writes it, and the answer does not come. The next try finds it.
    let lost = Arc::new(FailReads::new(Arc::new(rig.bus.connect(ROLE))));
    let rig = rig.restarted_on(lost.clone()).await;
    rig.current().await;
    rig.idle().await;
    lost.answers
        .lock()
        .unwrap()
        .extend([(DOC.into(), false), (DOC.into(), true)]);
    let msg = rig.request("ask-1", HEAD, json!({"by":"opened"}));
    let (reply, ()) = tokio::join!(rig.ask(&msg), async {
        lost.failed.notified().await;
        let doc = rig.doc().await.unwrap().value;
        assert_eq!(doc["state"], "read");
        assert_eq!(doc["read"]["refresh"]["asks"], json!(["ask-1"]));
        rig.clock.advance(chrono::Duration::seconds(1));
    });
    let doc = rig.doc().await.unwrap();
    assert_eq!(
        reply.value,
        Some(json!({"revision":doc.revision.0,"refresh":doc.value["read"]["refresh"]["id"]}))
    );
    let commits = rig
        .bus
        .writes()
        .into_iter()
        .filter(|w| w.name == DOC && w.value["read"]["refresh"]["asks"] == json!(["ask-1"]));
    assert_eq!(commits.count(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_stop_after_a_commit_whose_answer_is_lost_begins_again() {
    let rig = Rig::new().await;
    rig.read().await;
    let commit = rig.paused().await;
    let wrote = rig.bus.gate(&format!("wrote:{DOC}"));
    commit.open();
    wrote.reached().await;
    rig.work.abort();
    let committed = rig.doc().await.unwrap().value;
    assert_eq!(committed["state"], "read");
    let rig = rig.restarted().await;
    let doc = rig.current().await;
    assert_eq!(doc["read"]["refresh"]["causes"], json!(["start"]));
    assert_ne!(
        doc["read"]["refresh"]["id"],
        committed["read"]["refresh"]["id"]
    );
}

#[tokio::test(start_paused = true)]
async fn a_request_is_answered_by_a_read_that_began_after_it() {
    let rig = Rig::new().await;
    rig.read().await;
    let opened = || json!({"by":"opened"});
    // A read is under way. It has passed its first read of the forge.
    let begin = rig.bus.gate(&format!("wrote:{DOC}"));
    let early = rig.request("ask-early", HEAD, opened());
    let late = rig.request("ask-late", HEAD, opened());
    let story = async {
        begin.reached().await;
        let commit = rig.bus.gate(&format!("put:{DOC}"));
        begin.open();
        commit.reached().await;
        let late = rig.ask(&late);
        let (late, ()) = tokio::join!(late, async {
            rig.ingress.docs.risk.asked(1).await;
            commit.open();
        });
        late
    };
    let (first, second) = tokio::join!(rig.ask(&early), story);
    let doc = rig.doc().await.unwrap();
    assert_eq!(doc.value["read"]["refresh"]["asks"], json!(["ask-late"]));
    let value = |r: &hgl_ai_kit::Reply| r.value.clone().unwrap();
    assert_eq!(value(&second)["revision"], doc.revision.0);
    assert_eq!(
        value(&second)["refresh"],
        doc.value["read"]["refresh"]["id"]
    );
    assert_ne!(value(&first)["refresh"], value(&second)["refresh"]);
    assert!(value(&first)["revision"].as_u64() < value(&second)["revision"].as_u64());

    // Asked again it is what was read the first time, also after a restart.
    let calls = rig.world(|w| w.calls.len());
    let again = rig.ask(&late).await;
    assert!(again.repeated);
    assert_eq!(again.value, second.value);
    let mut other = late.clone();
    other.body["visit"] = json!({"by":"push","push":3});
    assert_eq!(rig.ask(&other).await.state, ReplyState::Refused);
    assert_eq!(rig.world(|w| w.calls.len()), calls);
}

#[tokio::test(start_paused = true)]
async fn requests_that_name_another_stay_or_no_open_pull_request_are_refused() {
    let rig = Rig::new().await;
    rig.read().await;
    let opened = || json!({"by":"opened"});
    let refused = async |msg: Message| {
        let reply = rig.ask(&msg).await;
        assert_eq!(reply.state, ReplyState::Refused, "{:?}", msg.body);
        reply.reason.unwrap()
    };
    refused(rig.request("a1", OTHER, opened())).await;
    refused(rig.request("a2", HEAD, json!({"by":"push","push":81}))).await;
    let calls = rig.world(|w| w.calls.len());
    let mut foreign = rig.request("a3", HEAD, opened());
    foreign.env.about.as_mut().unwrap().repo = Some("beta".into());
    refused(foreign).await;
    // Every bad example is refused, and the forge is not read for one.
    let bad = CONTRACTS
        .path()
        .join("forge/req.forge.refresh-risk.v1.examples/bad");
    let mut count = 0;
    for file in std::fs::read_dir(bad).unwrap() {
        let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
        let example: Value = serde_json::from_str(&text).unwrap();
        let mut msg = rig.request(&format!("bad-{count}"), HEAD, opened());
        msg.body = example["body"].clone();
        refused(msg).await;
        count += 1;
    }
    assert!(count > 0);
    assert_eq!(rig.world(|w| w.calls.len()), calls);
    rig.world(|w| w.pull["state"] = json!("closed"));
    refused(rig.request("a5", HEAD, opened())).await;
    let doc = rig.doc().await.unwrap().value;
    assert_eq!(doc["state"], "refreshing");
}

#[tokio::test(start_paused = true)]
async fn a_refresh_names_at_most_64_requests() {
    let rig = Rig::new().await;
    rig.read().await;
    let asks = (0..70)
        .map(|i| rig.request(&format!("ask-{i}"), HEAD, json!({"by":"opened"})))
        .collect::<Vec<_>>();
    // Requests that arrive while one read is under way wait together.
    let begin = rig.bus.gate(&format!("put:{DOC}"));
    rig.ingress.docs.risk.read_asked("alpha", 40, "first");
    begin.reached().await;
    let replies = futures::future::join_all(asks.iter().map(|m| rig.ask(m)));
    let (replies, ()) = tokio::join!(replies, async {
        rig.ingress.docs.risk.asked(70).await;
        begin.open();
    });
    // The first 64 share one refresh, and the others the next.
    let ids = replies
        .iter()
        .map(|r| r.value.clone().unwrap()["refresh"].clone())
        .collect::<Vec<_>>();
    assert!(ids[..64].iter().all(|id| *id == ids[0]));
    assert!(ids[64..].iter().all(|id| *id == ids[64]));
    assert_ne!(ids[0], ids[64]);
    let doc = rig.doc().await.unwrap().value;
    assert_eq!(doc["read"]["refresh"]["asks"].as_array().unwrap().len(), 6);
    assert!(replies.iter().all(|r| r.state == ReplyState::Done));
}

#[tokio::test(start_paused = true)]
async fn an_explicit_read_is_an_ask_of_the_next_refresh() {
    let rig = Rig::new().await;
    rig.read().await;
    let repo = &rig.ingress.repos[HERE];
    let hub = rig.ingress.hub.as_ref();
    rig.ingress.read(hub, repo, 40, Some("ov-1")).await.unwrap();
    let doc = rig.when(|v| v["read"]["refresh"]["asks"] == json!(["ov-1"]));
    let causes = &doc.await.value["read"]["refresh"]["causes"];
    assert!(causes.as_array().unwrap().contains(&json!("asked")));
}

#[tokio::test(start_paused = true)]
async fn an_explicit_read_that_was_published_before_a_stop_is_still_an_ask() {
    let rig = Rig::new().await;
    let read = async |rig: &Rig, number: u64, id: &str| {
        let repo = &rig.ingress.repos[HERE];
        let hub = rig.ingress.hub.as_ref();
        rig.ingress.read(hub, repo, number, Some(id)).await.unwrap();
        rig.idle().await;
    };
    read(&rig, 40, "ov-1").await;
    read(&rig, 41, "ov-2").await;
    let rig = rig.restarted().await;
    rig.idle().await;
    let asks = async |rig: &Rig| {
        let doc = rig.doc().await.unwrap().value;
        doc["read"]["refresh"]["asks"].clone()
    };
    assert_eq!(asks(&rig).await, Value::Null);
    read(&rig, 40, "ov-1").await;
    assert_eq!(asks(&rig).await, json!(["ov-1"]));
    // An issue has no such document.
    read(&rig, 41, "ov-2").await;
    let hub = rig.bus.connect(ROLE);
    assert_eq!(hub.doc_keys("doc.forge.risk.").await.unwrap(), [DOC]);
}

#[tokio::test(start_paused = true)]
async fn a_forge_that_is_down_is_tried_again_and_refuses_who_asked() {
    let rig = Rig::new().await;
    let whole = rig.read().await;
    rig.world(|w| w.down = vec!["pulls/40"]);
    let reply = rig
        .ask(&rig.request("ask-1", HEAD, json!({"by":"opened"})))
        .await;
    assert_eq!(reply.state, ReplyState::Refused);
    let doc = rig.doc().await.unwrap().value;
    assert_eq!(
        (&doc["state"], &doc["read"]),
        (&json!("refreshing"), &whole)
    );
    let shown = rig.ingress.docs.risk.check().line();
    assert!(shown.contains("alpha#40"), "{shown}");
    rig.world(|w| w.down.clear());
    rig.clock.advance(chrono::Duration::seconds(30));
    let doc = rig.when(|v| v["state"] == "read").await.value;
    assert_eq!(doc["read"]["refresh"]["causes"], json!(["reconcile"]));
    assert!(rig.ingress.docs.risk.check().line().starts_with("ok"));
}

#[tokio::test(start_paused = true)]
async fn the_document_goes_when_the_pull_request_is_closed_and_its_task_is_over() {
    let rig = Rig::new().await;
    rig.read().await;
    rig.world(|w| {
        w.pull["state"] = json!("closed");
        w.pull["closed_at"] = json!(DATE);
        let row = json!({"id":90,"type":"close","created_at":DATE});
        w.item(40).timeline.push(row);
        w.item(40).closed = true;
    });
    // The task goes on, so the last evidence stays, and it is not current.
    let rig = rig.restarted().await;
    rig.idle().await;
    let doc = rig.doc().await.unwrap().value;
    assert_eq!(doc["state"], "refreshing");
    // The start also publishes the closure that no delivery told.
    assert_eq!(doc["refreshing"]["causes"], json!(["event", "start"]));
    rig.world(|w| w.item(12).closed = true);
    rig.hook("issues", "closed", 12).await;
    rig.when(Value::is_null).await;
    assert!(rig.doc().await.is_none());
}

#[test]
fn figures_change_without_a_restart_and_a_bad_one_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("host.toml");
    let host = |risk: &str| {
        let text = format!(
            "[forge]\nurl='http://127.0.0.1:1/h'\nevents=[]\nsecret_file='s'\ntoken_file='t'\n\
             api_base='a'\nowner='o'\nrepositories=[]\nmain_branch='main'\nreview_bot='b'\n\
             [forge.hub]\nurl='u'\ncredential='c'\n{risk}"
        );
        std::fs::write(&file, text).unwrap();
    };
    host("");
    let docs = risk::Documents::new(&BTreeMap::new(), Figures::default(), Some(file.clone()));
    let risk = &docs.risk;
    let line = risk.check().line();
    assert!(line.starts_with("ok") && line.contains("references 64, retry_s 30"));
    assert!(line.contains("hub_retry_s 1, asks 64, result_bytes 1097728"));
    host("[forge.risk]\nreferences=2\nhub_retry_s=4\nasks=3\nresult_bytes=5000\n");
    let line = risk.check().line();
    assert!(line.contains("references 2, retry_s 30, hub_retry_s 4, asks 3, result_bytes 5000"));
    for bad in [
        "references=0",
        "retry_s=-1",
        "reference=3",
        "references='x'",
        "hub_retry_s=0",
        "asks=0",
        "asks=65",
        "result_bytes=0",
        "result_bytes=1097729",
    ] {
        host(&format!("[forge.risk]\n{bad}\n"));
        let line = risk.check().line();
        assert!(line.starts_with("warn"), "{bad}: {line}");
        assert!(line.contains("references 2, retry_s 30"), "{bad}: {line}");
    }
}
