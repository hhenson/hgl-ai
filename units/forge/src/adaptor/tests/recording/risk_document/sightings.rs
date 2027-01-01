//! What was seen once stays, whatever the forge shows later: the greatest id of
//! a timeline, and the labels that a webhook had when it came.
use super::review::asked;
use super::*;

const PAGE: &str = "issues/41/timeline?page=0";
const LATER: &str = "2026-12-18T17:00:01Z";

fn removal(id: u64) -> Value {
    event(id, false, "risk-high", DATE, owner())
}

fn row(number: u64, from: Option<u64>) -> Vec<(u64, String, Option<u64>)> {
    vec![(number, "risk-high".into(), from)]
}

fn state(doc: &Value, number: u64) -> Value {
    subject(&doc["read"], HERE, number)["transitions"]["state"].clone()
}

fn reached(doc: &Value) -> Value {
    doc["seen"]["timelines"].clone()
}

/// The owner adds the label on 41 and removes it again, both on record.
fn cleared_again(rig: &Rig) {
    rig.world(|w| {
        let added = event(350, true, "risk-high", LATER, owner());
        let gone = event(351, false, "risk-high", LATER, owner());
        w.item(41).timeline.extend([added, gone]);
    });
}

/// The task's history cannot be read, so no result is ever complete.
async fn never_complete() -> Rig {
    let mut world = World::new();
    world.edit("closes #41", DATE);
    world.down = vec!["issues/12/timeline?page=0"];
    world.item(41).timeline.push(removal(340));
    let rig = Rig::unbound(world).await;
    bind(&rig.bus, 40, 12).await;
    rig.restarted().await
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Again {
    /// In the issue itself, and gone before its labels are read.
    Issue,
    /// The same, and the timeline cannot be read then.
    Unread,
    /// In an event.
    Event,
}

#[tokio::test(start_paused = true)]
async fn a_removal_that_one_read_lost_does_not_count_for_a_later_sighting() {
    for first in [true, false] {
        for again in [Again::Issue, Again::Unread, Again::Event] {
            let what = format!("{first} {again:?}");
            let rig = never_complete().await;
            if first {
                rig.world(|w| w.item(41).labels = vec!["risk-high".into()]);
            }
            let doc = asked(&rig, "a").await;
            assert!(doc.get("kept").is_none(), "{what}");
            let from = first.then_some(341);
            assert_eq!(seen(&doc), from.map_or(vec![], |f| row(41, Some(f))));

            // The forge does not show the removal for a while.
            rig.world(|w| {
                w.item(41).timeline.truncate(1);
                w.item(41).labels = vec!["risk-high".into()];
            });
            if again == Again::Event {
                rig.hook("issues", "label_updated", 41).await;
                rig.world(|w| w.item(41).labels.clear());
            } else {
                rig.world(|w| {
                    w.at("issues/41/labels", 1, move |w| {
                        w.item(41).labels.clear();
                        if again == Again::Unread {
                            w.down.push(PAGE);
                        }
                    });
                });
            }
            let doc = asked(&rig, "b").await;
            assert_eq!(state(&doc, 41), "unknown", "{what}");
            if again == Again::Unread {
                assert_eq!(seen(&doc), row(41, None), "{what}");
                let last = json!([{"full_repo":HERE,"number":41,"last":340}]);
                assert_eq!(reached(&doc), last, "{what}");
            }
            rig.world(|w| w.down.truncate(1));
            let rig = rig.restarted().await;
            let doc = asked(&rig, "c").await;
            assert_eq!(seen(&doc), row(41, Some(341)), "{what}");

            rig.world(|w| w.item(41).timeline.push(removal(340)));
            let doc = asked(&rig, "d").await;
            assert_eq!(state(&doc, 41), "unknown", "{what}");
            assert_eq!(seen(&doc), row(41, Some(341)), "{what}");
            cleared_again(&rig);
            let doc = asked(&rig, "e").await;
            assert_eq!(state(&doc, 41), "known", "{what}");
            assert!(doc.get("seen").is_none(), "{what}: {}", doc["seen"]);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn how_far_a_timeline_was_read_is_kept_with_no_row_and_from_an_attempt_with_no_result() {
    let rig = never_complete().await;
    let doc = asked(&rig, "a").await;
    assert_eq!(state(&doc, 41), "known");
    assert!(doc.get("seen").is_none());
    // It is read further by an attempt that then cannot see the pull request.
    rig.world(|w| {
        let there = w.item(41);
        there.timeline.push(event(344, true, "bug", DATE, dev()));
        there.timeline.push(event(345, false, "bug", DATE, owner()));
        w.at("issues/41/labels", 2, |w| w.down.push("pulls/40"));
    });
    let request = rig.request("ask-1", HEAD, json!({"by":"opened"}));
    assert_eq!(rig.ask(&request).await.state, ReplyState::Refused);
    let last = json!([{"full_repo":HERE,"number":41,"last":345}]);
    assert_eq!(reached(&rig.doc().await.unwrap().value), last);
    // The next result has no timeline of 41 and no label there.
    rig.world(|w| {
        w.down.truncate(1);
        w.item(41).timeline.truncate(1);
        w.at("issues/41/labels", 1, |w| w.down.push(PAGE));
    });
    let doc = asked(&rig, "b").await;
    assert_eq!((state(&doc, 41), seen(&doc)), (json!("unknown"), vec![]));
    assert_eq!((reached(&doc), &doc["seen"]["whole"]), (last, &json!(true)));
}

#[tokio::test(start_paused = true)]
async fn a_timeline_that_does_not_fit_makes_the_memory_not_whole() {
    let last = (0..20_000).map(|n| json!({"full_repo":HERE,"number":n + 1_000,"last":n + 1}));
    let mut doc = json!({"repo":"alpha","pr":40,"state":"refreshing",
        "seen":{"labels":[],"whole":true,"timelines":last.collect::<Vec<_>>()}});
    let who = json!({"full_repo":HERE,"number":41});
    risk::see(&mut doc, &who, "risk-high");
    let seen = &doc["seen"];
    let kept = seen["timelines"].as_array().unwrap().len();
    assert!((1..20_000).contains(&kept), "{kept}");
    assert_eq!(seen["labels"].as_array().unwrap().len(), 1);
    // More than the greatest that was left out: no removal up to it counts.
    assert_eq!(
        (&seen["whole"], &seen["from"]),
        (&json!(false), &json!(20_001))
    );
    assert!(doc.to_string().len() <= MAX_DOC_BYTES - (16 << 10));
}

/// A signed hook with this label on what it is about, which the forge does not
/// show any more.
pub(super) async fn late(
    rig: &Rig,
    kind: &str,
    action: &str,
    number: u64,
) -> std::result::Result<(), StatusCode> {
    let labels = json!([{"id":1,"name":"risk-high"}, {"id":2,"name":""}, {"id":3}]);
    let payload = if kind == "pull_request" || kind == "pull_request_comment" {
        let mut pull = rig.world(|w| w.pull.clone());
        pull["labels"] = labels;
        json!({"action":action,"pull_request":pull,"sender":{"id":7}})
    } else {
        let comment = json!({"id":9,"body":"b","updated_at":DATE,"created_at":DATE,
            "user":{"id":21,"login":"dev-1"}});
        rig.world(|w| w.comments = vec![comment.clone()]);
        json!({"action":action,"is_pull":number == 40,"comment":comment,
            "issue":{"number":number,"labels":labels}})
    };
    delivery(&rig.ingress, signed(kind, payload)).await
}

#[tokio::test(start_paused = true)]
async fn the_labels_of_a_late_webhook_are_a_sighting_of_their_own() {
    let cases = [
        ("issues", "label_updated", 12),
        ("issues", "label_updated", 41),
        ("issues", "edited", 41),
        ("issue_comment", "deleted", 41),
        ("issue_comment", "deleted", 40),
        ("pull_request", "label_updated", 40),
        ("pull_request", "edited", 40),
        ("pull_request_comment", "created", 40),
    ];
    for (kind, action, number) in cases {
        let what = format!("{kind} {action} {number}");
        let rig = Rig::new().await;
        rig.world(|w| w.item(number).timeline.push(removal(340)));
        let doc = asked(&rig, "a").await;
        assert_eq!(doc["read"]["complete"], true, "{what}");
        // The second one tells the forge nothing new.
        for _ in 0..2 {
            late(&rig, kind, action, number).await.unwrap();
        }
        let rig = rig.restarted().await;
        for id in ["b", "c"] {
            let doc = asked(&rig, id).await;
            assert_eq!(state(&doc, number), "unknown", "{what}");
            assert_eq!(seen(&doc), row(number, Some(341)), "{what}");
        }
        rig.world(|w| {
            let added = event(350, true, "risk-high", LATER, dev());
            let gone = event(351, false, "risk-high", LATER, owner());
            w.item(number).timeline.extend([added, gone]);
        });
        let doc = asked(&rig, "d").await;
        assert_eq!(doc["read"]["complete"], true, "{what}");
        assert_eq!(seen(&doc), [], "{what}");
    }
}

#[tokio::test(start_paused = true)]
async fn the_labels_of_a_webhook_are_kept_before_the_forge_is_read_for_it() {
    for (kind, path, number) in [
        ("issues", "issues/41", 41),
        ("pull_request", "pulls/40", 40),
    ] {
        let rig = Rig::new().await;
        rig.idle().await;
        rig.work.abort();
        rig.world(|w| w.down = vec![path]);
        let failed = late(&rig, kind, "label_updated", number).await;
        assert_eq!(failed, Err(StatusCode::BAD_GATEWAY), "{kind}");
        let doc = rig.doc().await.unwrap().value;
        valid("doc.forge.risk.v2", &doc);
        assert_eq!(doc["state"], "refreshing", "{kind}");
        assert_eq!(seen(&doc), row(number, None), "{kind}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_retry_that_is_due_under_a_fence_does_not_keep_the_worker_awake() {
    let rig = Rig::new().await;
    rig.read().await;
    rig.world(|w| w.down = vec!["pulls/40"]);
    let request = rig.request("ask-1", HEAD, json!({"by":"opened"}));
    assert_eq!(rig.ask(&request).await.state, ReplyState::Refused);
    rig.idle().await;
    rig.work.abort();
    let hub = rig.bus.connect(ROLE);
    let risk = &rig.ingress.docs.risk;
    let at = hub.clock().now() + chrono::Duration::seconds(30);
    assert_eq!(risk.sleeps(hub.clock().now()), Some(Some(at)));
    let pull = risk::Subject::Pull(40);
    let fence = risk.before(&hub, "alpha", pull, &[]).await.unwrap();
    rig.clock.advance(chrono::Duration::seconds(30));
    // It would wake for a time that has passed, and find nothing to do.
    assert_eq!(risk.sleeps(hub.clock().now()), Some(None));
    let mut waits = risk.waits.subscribe();
    waits.mark_unchanged();
    let work = AbortOnDrop(tokio::spawn(risk::work(
        rig.ingress.clone(),
        risk::Kind::Risk,
    )));
    waits.changed().await.unwrap();
    // One turn, and no other for as long as the fence is there.
    let turns = *waits.borrow_and_update();
    rig.clock.advance(chrono::Duration::hours(10));
    tokio::task::yield_now().await;
    assert_eq!(*waits.borrow(), turns);
    assert!(!work.0.is_finished());
    rig.world(|w| w.down.clear());
    drop(fence);
    rig.current().await;
    rig.idle().await;
    tokio::task::yield_now().await;
    // The end of the fence woke it. After the attempt it sleeps, and the wake
    // that the attempt itself left gives one more turn.
    assert_eq!(*waits.borrow(), turns + 2);
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn only_a_new_removal_between_name_reads_accounts_for_the_sighting() {
    for removed_first in [false, true] {
        let rig = Rig::new().await;
        rig.idle().await;
        let change = |w: &mut World| {
            w.item(41).labels = vec!["tier-3".into()];
            w.item(41).timeline.extend([
                event(243258, true, "tier-3", DATE, dev()),
                event(243259, false, "tier-2", DATE, dev()),
            ]);
        };
        if removed_first {
            rig.world(change);
            assert_eq!(asked(&rig, "prior").await["read"]["complete"], true);
        }
        rig.world(|w| {
            w.item(41).labels = vec!["tier-2".into()];
            // The closing set reads the timeline before the first names.
            w.at("issues/41/labels", 1, move |w| {
                w.at(PAGE, 1, move |w| {
                    if removed_first {
                        w.item(41).labels = vec!["tier-3".into()];
                    } else {
                        change(w);
                    }
                })
            });
        });
        let changed = asked(&rig, "changed").await;
        assert_eq!(state(&changed, 41), "unknown");
        let from = if removed_first { 243260 } else { 243259 };
        assert!(seen(&changed).contains(&(41, "tier-2".into(), Some(from))));
        rig.world(|w| {
            // A different, accounted label sorts ahead of the missing one.
            w.item(41)
                .timeline
                .push(event(243930, false, "other", LATER, dev()));
            let gone = event(243931, false, "wide:wait", LATER, dev());
            w.item(41).timeline.push(gone);
        });
        for id in ["first", "second"] {
            let doc = asked(&rig, id).await;
            assert_eq!(doc["read"]["complete"], !removed_first);
            if removed_first {
                let reason = risk::missing_label(&doc).unwrap();
                for detail in ["PR #40", "tier-2", "owner/alpha#41", "owner add and remove"] {
                    assert!(reason.contains(detail), "{reason}");
                }
            } else {
                assert!(seen(&doc).is_empty());
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn the_pr_retry_keeps_the_order_when_its_timeline_changed() {
    for lost in [false, true] {
        the_pr_retry_keeps_the_order(lost).await;
    }
}

/// `lost`: the hub writes what the discarded attempt saw, and no answer comes.
async fn the_pr_retry_keeps_the_order(lost: bool) {
    let rig = Rig::new().await;
    let hub = Arc::new(FailReads::new(Arc::new(rig.bus.connect(ROLE))));
    let rig = rig.restarted_on(hub.clone()).await;
    rig.current().await;
    rig.idle().await;
    // A webhook recorded the label before the attempt took its revision.
    let mut doc = rig.doc().await.unwrap();
    risk::see(
        &mut doc.value,
        &json!({"full_repo":HERE,"number":40}),
        "tier-2",
    );
    assert_eq!(seen(&doc.value), [(40, "tier-2".into(), None)]);
    rig.bus
        .connect(ROLE)
        .doc_update(DOC, doc.value, doc.revision)
        .await
        .unwrap();
    rig.world(|w| {
        w.item(40).labels = vec!["tier-2".into()];
        w.pull["labels"] = json!([{"id":2,"name":"tier-2"}]);
        // First the push lookup, then the history between the name reads.
        w.at("issues/40/labels", 1, |w| {
            w.at("issues/40/timeline?page=0", 1, |w| {
                w.item(40).labels = vec!["tier-3".into()];
                w.pull["labels"] = json!([{"id":3,"name":"tier-3"}]);
                w.item(40).timeline.extend([
                    event(243258, true, "tier-3", DATE, dev()),
                    event(243259, false, "tier-2", DATE, owner()),
                    event(243931, false, "wide:wait", LATER, dev()),
                ]);
            })
        });
    });
    if lost {
        // The first is the `refreshing` of the attempt.
        let answers = [(DOC.into(), false), (DOC.into(), true)];
        hub.answers.lock().unwrap().extend(answers);
    }
    let (doc, ()) = tokio::join!(asked(&rig, "switch"), async {
        if lost {
            hub.failed.notified().await;
            rig.clock.advance(chrono::Duration::seconds(1));
        }
    });
    assert_eq!(doc["read"]["complete"], true);
    assert_eq!(
        subject(&doc["read"], HERE, 40)["labels"]["names"],
        json!(["tier-3"])
    );
    assert!(seen(&doc).is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_owner_removal_seen_in_a_doubtful_or_partial_read_is_never_new_again() {
    const NEXT: &str = "issues/12/timeline?limit=30&page=2";
    for partial in [false, true] {
        let rig = Rig::new().await;
        rig.idle().await;
        rig.world(|w| {
            // Only the binding names the task. No closing lookup sees the ID.
            w.edit("", DATE);
            let timeline = &mut w.item(12).timeline;
            if partial {
                // At the size of a page the next one is asked for too, and it fails.
                timeline.extend((0..28).map(|i| json!({"id":300 + i,"type":"comment"})));
                timeline.push(event(243259, false, "tier-2", DATE, owner()));
                assert_eq!(timeline.len(), 30);
                w.down = vec![NEXT];
            } else {
                timeline.extend([event(243259, false, "tier-2", DATE, owner()), Value::Null]);
                w.at("issues/12/timeline?page=0", 2, |w| {
                    w.item(12).timeline.pop();
                });
            }
        });
        let doc = asked(&rig, "doubt").await;
        assert_eq!(state(&doc, 12), "unknown");
        let last = reached(&doc);
        let mut last = last.as_array().unwrap().iter();
        assert!(last.any(|row| row["number"] == 12 && row["last"] == 243259));
        rig.world(|w| {
            w.down.clear();
            w.item(12).labels = vec!["tier-2".into()];
            w.at("issues/12/labels", 2, |w| w.item(12).labels.clear());
        });
        for id in ["changed", "stable"] {
            let doc = asked(&rig, id).await;
            assert_eq!(state(&doc, 12), "unknown");
            assert_eq!(seen(&doc), [(12, "tier-2".into(), Some(243260))]);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_null_row_in_the_timeline_of_the_removal_leaves_the_ordinary_order() {
    // `late`: only the read that confirms the `null` row shows the removal.
    for (null, late) in [(false, false), (true, false), (true, true)] {
        let rig = Rig::new().await;
        rig.idle().await;
        rig.world(|w| {
            w.edit("", DATE);
            w.item(12).labels = vec!["tier-2".into()];
            if late {
                w.item(12).timeline.push(Value::Null);
            }
            w.at(
                "issues/12/timeline?page=0",
                if late { 2 } else { 1 },
                move |w| {
                    let item = w.item(12);
                    item.labels.clear();
                    item.timeline
                        .push(event(243259, false, "tier-2", DATE, owner()));
                    // It can be the record of a later addition.
                    item.timeline.extend((null && !late).then_some(Value::Null));
                },
            );
        });
        let doc = asked(&rig, "changed").await;
        assert_eq!(state(&doc, 12), "unknown");
        let from = if null { 243260 } else { 243259 };
        assert_eq!(seen(&doc), [(12, "tier-2".into(), Some(from))]);
        let doc = asked(&rig, "stable").await;
        assert_eq!(state(&doc, 12), if null { "unknown" } else { "known" });
    }
}

#[tokio::test(start_paused = true)]
async fn an_earlier_omission_does_not_hide_the_retained_unexplained_label() {
    // The last two doubt the removal by the owner also for any other label.
    for from in [Some(242), Some(243260), None] {
        an_earlier_omission(from).await;
    }
}

async fn an_earlier_omission(from: Option<u64>) {
    let rig = Rig::new().await;
    rig.idle().await;
    let mut doc = rig.doc().await.unwrap();
    doc.value["seen"] = json!({"whole":false,"labels":[
        {"full_repo":HERE,"number":41,"label":"tier-2","from":243260}
    ]});
    if let Some(from) = from {
        doc.value["seen"]["from"] = json!(from);
    }
    rig.bus
        .connect(ROLE)
        .doc_update(DOC, doc.value, doc.revision)
        .await
        .unwrap();
    rig.world(|w| {
        w.item(41).timeline.extend([
            event(243258, true, "tier-3", DATE, dev()),
            event(243259, false, "tier-2", DATE, owner()),
        ]);
        w.item(41).labels = vec!["tier-3".into()];
    });
    for id in ["first", "second"] {
        let doc = asked(&rig, id).await;
        assert_eq!(doc["seen"]["whole"], false);
        assert!(risk::missing_label(&doc).unwrap().contains("tier-2"));
    }
}

#[tokio::test(start_paused = true)]
async fn a_removal_seen_by_a_reference_is_never_new_again() {
    for (shared, fails) in [(true, true), (false, true), (false, false)] {
        a_removal_seen_by_a_reference(shared, fails).await;
    }
}

/// `shared`: the read by the new name shows the other records meanwhile. If not,
/// it shows none. `fails`: the read by the old name fails after it showed the removal.
async fn a_removal_seen_by_a_reference(shared: bool, fails: bool) {
    let to = ("owner/tools".to_owned(), 5);
    let mut world = World::new();
    // The task has moved, and the pull request names it where it was.
    let rows = |n: u64| (0..n).map(|i| json!({"id":300 + i,"type":"comment"}));
    let removed = || event(243259, false, "tier-2", DATE, owner());
    let old = world.item(12);
    old.moved = Some(to.clone());
    old.timeline.extend(rows(28).chain([removed()]));
    assert_eq!(old.timeline.len(), 30);
    let whole = [closes(212)]
        .into_iter()
        .chain(rows(28))
        .collect::<Vec<_>>();
    let tools = Item {
        timeline: if shared { whole.clone() } else { vec![] },
        ..Item::default()
    };
    world.items.insert(to.clone(), tools);
    if fails {
        world.down = vec!["issues/12/timeline?limit=30&page=2"];
    }
    let rig = Rig::unbound(world).await;
    bind(&rig.bus, 40, 12).await;
    let rig = rig.restarted().await;
    // Only the read by the old name shows the removal.
    asked(&rig, "partial").await;
    rig.world(|w| {
        w.down.clear();
        w.edit("", DATE);
        let tools = w.items.get_mut(&to).unwrap();
        tools.labels = vec!["tier-2".into()];
        tools.timeline = whole;
        tools.timeline.push(removed());
        w.at("owner/tools/issues/5/labels", 2, |w| {
            let tools = w.items.get_mut(&("owner/tools".to_owned(), 5)).unwrap();
            tools.labels.clear();
        });
    });
    for id in ["changed", "stable"] {
        let doc = asked(&rig, id).await;
        let history = &subject(&doc["read"], "owner/tools", 5)["transitions"];
        assert_eq!(history["state"], "unknown");
        assert_eq!(seen(&doc), [(5, "tier-2".into(), Some(243260))]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_whole_read_by_a_reference_bounds_what_the_same_attempt_sees() {
    const LABELS: &str = "owner/tools/issues/5/labels";
    let tools = |w: &mut World, change: fn(&mut Item)| {
        let to = ("owner/tools".to_owned(), 5);
        change(w.items.get_mut(&to).unwrap());
    };
    // `older`: the read by the new name shows a removal from before that one.
    for older in [false, true] {
        let mut world = World::new();
        let to = ("owner/tools".to_owned(), 5);
        let old = world.item(12);
        old.moved = Some(to.clone());
        let removed = |id| event(id, false, "tier-2", DATE, owner());
        old.timeline.push(removed(243259));
        let item = Item {
            timeline: older.then(|| removed(243000)).into_iter().collect(),
            ..Item::default()
        };
        world.items.insert(to, item);
        let rig = Rig::unbound(world).await;
        bind(&rig.bus, 40, 12).await;
        // The first attempt with the task is the one that sees the label.
        rig.world(|w| {
            tools(w, |t| t.labels = vec!["tier-2".into()]);
            w.at(LABELS, 2, move |w| tools(w, |t| t.labels.clear()));
        });
        let rig = rig.restarted().await;
        let doc = rig.current().await;
        let order = [(5, "tier-2".into(), Some(243260))];
        assert_eq!(seen(&doc), order, "{older}");
        rig.world(|w| {
            w.edit("", DATE);
            tools(w, |t| {
                t.timeline = vec![event(243259, false, "tier-2", DATE, owner())];
            });
        });
        let doc = asked(&rig, "stable").await;
        let history = &subject(&doc["read"], "owner/tools", 5)["transitions"];
        assert_eq!(history["state"], "unknown");
        assert_eq!(seen(&doc), order, "{older}");
    }
}

#[tokio::test(start_paused = true)]
async fn every_look_at_the_pr_says_how_far_its_timeline_was_read() {
    let comment = |w: &mut World| {
        let comment = json!({"id":5000,"type":"comment"});
        w.item(40).timeline.push(comment);
    };
    let last = json!([{"full_repo":HERE,"number":40,"last":5000}]);
    // Only the last look shows it, and the result stands.
    let rig = Rig::new().await;
    rig.idle().await;
    rig.world(|w| w.at("pulls/40", 2, comment));
    let doc = asked(&rig, "last").await;
    assert_eq!(doc["read"]["complete"], true);
    assert_eq!(reached(&doc), last);

    // The first look shows it, and then the hub does not say which visit it is.
    let rig = Rig::new().await;
    let hub = Arc::new(FailReads::new(Arc::new(rig.bus.connect(ROLE))));
    let rig = rig.restarted_on(hub.clone()).await;
    rig.current().await;
    rig.idle().await;
    rig.world(comment);
    let visit = ("alpha", None::<u64>, Some(40_u64), "open");
    let visit = format!("doc.forge.last.{}", crate::fact::digest(&visit));
    hub.reads.lock().unwrap().push_back(visit);
    rig.ingress.docs.risk.read_asked("alpha", 40, "first");
    let doc = rig.when(|v| v["state"] == "refreshing" && reached(v) == last);
    doc.await;
}
