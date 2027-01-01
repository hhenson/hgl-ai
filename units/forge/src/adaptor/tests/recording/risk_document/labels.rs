//! What each subject shows: the closing set, the labels and their history.
use super::*;

#[tokio::test(start_paused = true)]
async fn the_task_and_each_closing_issue_are_subjects_of_their_own() {
    let rig = Rig::new().await;
    rig.world(|w| {
        w.edit(
            "Closes #12, #41, other/beta#12, #50, #60; see #70 and none/there#5",
            DATE,
        );
        let there = |timeline: Vec<Value>| Item {
            timeline,
            ..Item::default()
        };
        let mut beta = there(vec![closes(5)]);
        beta.labels = vec!["risk-high".into()];
        beta.timeline.push(event(6, true, "risk-high", DATE, dev()));
        w.items.insert(("other/beta".into(), 12), beta);
        // A pull request closes nothing, and an issue can have moved.
        let mut pull = there(vec![closes(7)]);
        pull.pull = true;
        w.items.insert((HERE.into(), 50), pull);
        let mut moved = there(vec![closes(9)]);
        moved.moved = Some(("Owner/tools".into(), 5));
        w.items.insert((HERE.into(), 60), moved);
        w.items.insert(("owner/tools".into(), 5), there(vec![]));
        w.items.insert((HERE.into(), 70), there(vec![]));
        // Named only in a comment, and reopened by a later action.
        w.comments = vec![json!({"id":1,"body":"fixes #80 and resolves #90"})];
        w.items.insert((HERE.into(), 80), there(vec![closes(10)]));
        let mut undone = closes(12);
        undone["ref_action"] = json!("reopens");
        w.items
            .insert((HERE.into(), 90), there(vec![undone, closes(11)]));
    });
    rig.hook("pull_request", "edited", 40).await;
    let doc = rig.current().await;
    let read = &doc["read"];
    assert_eq!(read["complete"], true, "{read:#}");
    assert_eq!(read["task"]["to"], json!({"full_repo":HERE,"number":12}));
    assert_eq!(read["visit"], json!({"by":"opened"}));
    assert_eq!(read["head"], HEAD);
    let named = read["closing"]["references"].as_array().unwrap();
    let named = named
        .iter()
        .map(|r| {
            (
                r["named"]["number"].as_u64().unwrap(),
                r["is"].as_str().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        named,
        [
            (12, "issue"),
            (12, "issue"),
            (41, "issue"),
            (50, "pull-request"),
            (60, "issue"),
            (80, "issue"),
        ]
        .map(|(n, is)| (n, is))
    );
    let mut subjects = numbers(read);
    subjects.sort();
    assert_eq!(
        subjects,
        [
            ("other/beta".to_owned(), 12),
            (HERE.to_owned(), 12),
            (HERE.to_owned(), 40),
            (HERE.to_owned(), 41),
            (HERE.to_owned(), 80),
            ("owner/tools".to_owned(), 5),
        ]
    );
    let beta = subject(read, "other/beta", 12);
    assert_eq!(beta["labels"]["names"], json!(["risk-high"]));
    assert_eq!(subject(read, HERE, 12)["labels"]["names"], json!([]));
}

#[tokio::test(start_paused = true)]
async fn a_set_that_is_empty_is_told_from_one_that_is_not_known() {
    let rig = Rig::unbound(World::new()).await.restarted().await;
    let read = rig.read().await;
    // No task is bound, and the number of the pull request is not taken for it.
    assert_eq!(read["task"], Value::Null);
    assert_eq!(read["complete"], true);
    rig.world(|w| w.edit("", "2026-12-18T17:00:01Z"));
    rig.hook("pull_request", "edited", 40).await;
    let empty = rig.current().await;
    assert_eq!(
        empty["read"]["closing"],
        json!({"state":"known","references":[]})
    );
    assert_eq!(empty["read"]["complete"], true);
    for (path, body) in [
        ("issues/40/comments?limit=50", ""),
        ("issues/41/timeline?page=0", "closes #41"),
    ] {
        rig.world(|w| {
            w.down = vec![path];
            let at = if body.is_empty() { 2 } else { 3 };
            w.edit(body, &format!("2026-12-18T17:00:0{at}Z"));
        });
        rig.hook("pull_request", "edited", 40).await;
        let doc = rig.current().await;
        assert_eq!(doc["read"]["closing"]["state"], "unknown", "{path}");
        assert_eq!(doc["read"]["complete"], false);
        assert_eq!(doc["kept"], empty["read"], "{path}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_issue_that_is_gone_or_a_task_that_is_a_pull_request_is_not_complete() {
    let rig = Rig::new().await;
    rig.read().await;
    // It was closed by this text, and is gone when it is read as an issue.
    rig.world(|w| {
        w.at("alpha/issues/41", 1, |w| {
            w.items.remove(&(HERE.to_owned(), 41));
        });
        w.edit("closes #41", "2026-12-18T17:00:01Z");
    });
    rig.hook("pull_request", "edited", 40).await;
    let doc = rig.current().await;
    let reference = &doc["read"]["closing"]["references"][0];
    assert_eq!(reference["is"], "unknown");
    assert_eq!(doc["read"]["complete"], false);
    rig.world(|w| {
        w.item(12).pull = true;
        w.edit("", "2026-12-18T17:00:02Z");
    });
    rig.hook("pull_request", "edited", 40).await;
    let doc = rig.current().await;
    assert_eq!(doc["read"]["task"]["is"], "pull-request");
    assert_eq!(doc["read"]["complete"], false);
}

// Forgejo counts another user's draft, and does not show it.
#[tokio::test(start_paused = true)]
async fn a_hidden_draft_review_does_not_make_the_closing_issues_unknown() {
    let mut world = World::new();
    world.edit("", DATE);
    world.reviews = vec![vec![json!({"id":9,"body":"Closes #41"})]];
    world.hidden = 1;
    let rig = Rig::unbound(world).await.restarted().await;
    let read = rig.read().await;
    assert_eq!(read["complete"], true, "{read:#}");
    assert_eq!(closing_numbers(&read), [41]);
}

#[tokio::test(start_paused = true)]
async fn a_visible_draft_review_names_no_closing_issue() {
    let mut world = World::new();
    world.edit("", DATE);
    // The forge has a closing record for both issues.
    world.reviews = vec![
        vec![json!({"id":9,"body":"Closes #12"})],
        vec![json!({"id":10,"body":"Closes #41"})],
    ];
    world.draft = Some(1);
    let rig = Rig::unbound(world).await.restarted().await;
    let read = rig.read().await;
    assert_eq!(read["complete"], true, "{read:#}");
    assert_eq!(closing_numbers(&read), [41]);
    let draft = "pulls/40/reviews/1/comments";
    assert!(rig.world(|w| w.calls.iter().all(|path| !path.ends_with(draft))));
}

fn closing_numbers(read: &Value) -> Vec<u64> {
    let rows = read["closing"]["references"].as_array().unwrap();
    rows.iter()
        .map(|r| r["named"]["number"].as_u64().unwrap())
        .collect()
}

// v2's only_the_owner_can_clear_risk_high_on_a_pr_or_issue.
#[tokio::test(start_paused = true)]
async fn the_latest_transition_names_who_made_it() {
    let early = "2026-12-18T16:00:00Z";
    let renamed = json!({"id":99,"login":"Owner"});
    let ghost = json!({"id":-1,"login":"Ghost"});
    for number in [40, 12, 41] {
        for (user, actor) in [
            (owner(), json!({"id":8,"login":"owner","owner":true})),
            (dev(), json!({"id":21,"login":"dev-1","owner":false})),
            // The owner's name on another account is not the owner.
            (
                renamed.clone(),
                json!({"id":99,"login":"Owner","owner":false}),
            ),
            (Value::Null, Value::Null),
            (ghost.clone(), Value::Null),
        ] {
            let mut world = World::new();
            // Tied times over pages in no order: the greatest id decides.
            world.item(number).timeline.extend([
                event(304, false, "Risk-High", DATE, user),
                event(302, false, "risk-high", DATE, owner()),
                event(303, true, "risk-high", DATE, dev()),
                event(309, true, "risk-high", early, dev()),
            ]);
            let rig = Rig::unbound(world).await;
            bind(&rig.bus, 40, 12).await;
            let rig = rig.restarted().await;
            let read = rig.read().await;
            assert_eq!(read["complete"], true, "{number}: {read:#}");
            assert_eq!(
                subject(&read, HERE, number)["transitions"]["latest"],
                json!([{"label":"Risk-High","action":"removed","id":304,"at":DATE,"actor":actor}])
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn the_owner_of_a_linked_repository_is_not_the_owner() {
    let mut world = World::new();
    world.edit("closes other/beta#12", DATE);
    let user = json!({"id":50,"login":"other"});
    let mine = event(302, false, "tier-3", DATE, owner());
    let beta = Item {
        timeline: vec![closes(5), event(301, false, "risk-high", DATE, user), mine],
        ..Item::default()
    };
    world.items.insert(("other/beta".into(), 12), beta);
    let rig = Rig::unbound(world).await.restarted().await;
    let read = rig.read().await;
    let subject = subject(&read, "other/beta", 12);
    let latest = subject["transitions"]["latest"].as_array().unwrap();
    let owns = |label: &str| {
        let row = latest.iter().find(|t| t["label"] == label).unwrap();
        row["actor"]["owner"].clone()
    };
    assert_eq!(
        (owns("risk-high"), owns("tier-3")),
        (json!(false), json!(true))
    );
}

#[tokio::test(start_paused = true)]
async fn a_label_added_again_is_the_latest_transition() {
    let mut world = World::new();
    let item = world.item(41);
    item.labels = vec!["risk-high".into()];
    item.timeline.extend([
        event(301, true, "risk-high", "2026-12-18T15:00:00Z", dev()),
        event(302, false, "risk-high", "2026-12-18T16:00:00Z", owner()),
        event(303, true, "risk-high", DATE, dev()),
    ]);
    let rig = Rig::unbound(world).await.restarted().await;
    let read = rig.read().await;
    let last = &subject(&read, HERE, 41)["transitions"]["latest"][0];
    assert_eq!(
        (&last["action"], &last["id"]),
        (&json!("added"), &json!(303))
    );
}

#[tokio::test(start_paused = true)]
async fn a_label_change_after_many_records_is_seen() {
    // With the reference and the change: one page, one more, and more than two.
    for before in [48, 49, 110] {
        let mut world = World::new();
        let item = world.item(41);
        item.labels = vec!["risk-high".into()];
        item.timeline.extend(remarks(401..401 + before));
        item.timeline
            .push(event(900, true, "risk-high", DATE, dev()));
        let rig = Rig::unbound(world).await.restarted().await;
        let read = rig.read().await;
        let transitions = &subject(&read, HERE, 41)["transitions"];
        assert_eq!(transitions["state"], "known", "{before}: {read:#}");
        assert_eq!(transitions["last"], 900, "{before}");
        let last = &transitions["latest"][0];
        assert_eq!(
            (&last["label"], &last["action"], &last["id"]),
            (&json!("risk-high"), &json!("added"), &json!(900)),
            "{before}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_history_that_is_not_whole_is_unknown_and_never_empty() {
    type Break = fn(&mut World);
    let cases: [(&str, Break); 7] = [
        ("the forge cuts it", |w| {
            w.item(12).timeline.extend(remarks(401..461));
            w.cut = Some(50);
        }),
        ("a label that was deleted", |w| {
            let mut row = event(301, false, "x", DATE, owner());
            row["label"] = Value::Null;
            w.item(12).timeline.push(row);
        }),
        ("no action", |w| {
            let mut row = event(301, false, "x", DATE, owner());
            row["body"] = Value::Null;
            w.item(12).timeline.push(row);
        }),
        ("no time", |w| {
            let row = event(301, false, "x", "yesterday", owner());
            w.item(12).timeline.push(row);
        }),
        ("the owner cannot be verified", |w| {
            let row = event(301, false, "x", DATE, owner());
            w.item(12).timeline.push(row);
            w.down = vec!["users/Owner"];
        }),
        ("the label is there though it was removed", |w| {
            w.item(12).labels = vec!["x".into()];
            let row = event(301, false, "x", DATE, owner());
            w.item(12).timeline.push(row);
        }),
        ("the labels change while the history is read", |w| {
            w.at("issues/12/labels", 2, |w| {
                w.item(12).labels = vec!["risk-high".into()];
            });
        }),
    ];
    for (what, change) in cases {
        let mut world = World::new();
        world.edit("", DATE);
        change(&mut world);
        let rig = Rig::unbound(world).await;
        bind(&rig.bus, 40, 12).await;
        let rig = rig.restarted().await;
        let read = rig.read().await;
        let row = subject(&read, HERE, 12);
        assert_eq!(row["transitions"]["state"], "unknown", "{what}");
        assert_eq!(row["labels"]["state"], "known", "{what}");
        assert_eq!(read["complete"], false, "{what}");
        // Another subject is judged by its own history alone.
        assert_eq!(subject(&read, HERE, 40)["transitions"]["state"], "known");
    }
}

#[tokio::test(start_paused = true)]
async fn a_label_that_went_without_a_record_stays_unknown_until_there_is_one() {
    // An event alone showed it, or an earlier result.
    for by_event in [true, false] {
        let mut rig = Rig::unbound(World::new()).await.restarted().await;
        rig.read().await;
        rig.world(|w| w.item(41).labels = vec!["risk-high".into()]);
        if by_event {
            // It is gone before the attempt after the event reads it.
            rig.world(|w| w.at("issues/41/labels", 1, |w| w.item(41).labels.clear()));
        }
        rig.hook("issues", "label_updated", 41).await;
        let doc = rig.current().await;
        if !by_event {
            let row = subject(&doc["read"], HERE, 41);
            assert_eq!(row["labels"]["names"], json!(["risk-high"]));
            assert!(doc.get("seen").is_none());
            rig.world(|w| w.item(41).labels.clear());
            rig.hook("issues", "label_cleared", 41).await;
        }
        for _ in 0..3 {
            let doc = rig.current().await;
            let row = subject(&doc["read"], HERE, 41);
            assert_eq!(row["labels"], json!({"state":"known","names":[]}));
            assert_eq!(row["transitions"]["state"], "unknown");
            // The reason is the adaptor's own text and never the forge's.
            let reason = row["transitions"]["reason"].as_str().unwrap();
            assert!(!reason.contains("risk-high"));
            // A later record than the last one there accounts for it.
            assert_eq!(seen(&doc), [(41, "risk-high".to_owned(), Some(242))]);
            assert_eq!(doc["seen"]["whole"], true);
            rig = rig.restarted().await;
        }
        rig.world(|w| {
            let row = event(340, false, "risk-high", DATE, owner());
            w.item(41).timeline.push(row);
        });
        let rig = rig.restarted().await;
        let doc = rig.when(|v| v["read"]["complete"] == true && v["state"] == "read");
        let doc = doc.await.value;
        let row = subject(&doc["read"], HERE, 41);
        assert_eq!(row["transitions"]["latest"][0]["id"], 340);
        assert!(doc.get("kept").is_none() && doc.get("seen").is_none());
    }
}

// Forgejo's answer once a comment that named the issue is deleted (#3455).
#[tokio::test(start_paused = true)]
async fn a_reference_whose_comment_was_deleted_leaves_the_history_known() {
    let mut world = World::new();
    let early = "2026-12-18T16:00:00Z";
    world.item(12).timeline.extend([
        event(301, true, "risk-high", early, dev()),
        json!({"id":302,"type":"comment_ref"}),
        event(303, false, "risk-high", DATE, owner()),
        json!({"id":304,"type":"comment_ref"}),
    ]);
    let rig = Rig::unbound(world).await;
    bind(&rig.bus, 40, 12).await;
    let mut rig = rig.restarted().await;
    let before = rig.read().await;
    assert_eq!(before["complete"], true, "{before:#}");
    rig.world(|w| {
        w.item(12).timeline[2] = Value::Null;
        w.item(12).timeline[4] = Value::Null;
    });
    rig.hook("issues", "label_updated", 12).await;
    for _ in 0..2 {
        let doc = rig.current().await;
        let read = &doc["read"];
        assert_eq!(read["complete"], true, "{read:#}");
        // `last` was read as 304, and does not fall with the row.
        assert_eq!(
            subject(read, HERE, 12)["transitions"],
            subject(&before, HERE, 12)["transitions"]
        );
        assert!(doc.get("seen").is_none());
        rig = rig.restarted().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_null_row_from_the_first_read_on_does_not_count_for_the_last_id() {
    let mut world = World::new();
    world.edit("", DATE);
    world.item(12).timeline.extend([
        event(301, false, "risk-high", DATE, owner()),
        Value::Null,
        Value::Null,
    ]);
    let rig = Rig::unbound(world).await;
    bind(&rig.bus, 40, 12).await;
    let rig = rig.restarted().await;
    let read = rig.read().await;
    let transitions = &subject(&read, HERE, 12)["transitions"];
    assert_eq!(transitions["state"], "known", "{read:#}");
    assert_eq!(transitions["last"], 301);
    assert_eq!(transitions["latest"][0]["id"], 301);
}

#[tokio::test(start_paused = true)]
async fn a_null_row_that_a_second_read_does_not_confirm_makes_the_history_unknown() {
    const PAGE: &str = "issues/12/timeline?page=0";
    // The second read shows a record of a label there, or fails.
    for shows in [true, false] {
        let mut world = World::new();
        world.edit("", DATE);
        world.item(12).timeline.push(Value::Null);
        world.at(PAGE, 2, move |w| {
            if shows {
                w.item(12).timeline[1] = event(301, true, "risk-high", DATE, dev());
            } else {
                w.down = vec![PAGE];
            }
        });
        let rig = Rig::unbound(world).await;
        bind(&rig.bus, 40, 12).await;
        let rig = rig.restarted().await;
        let doc = rig.when(|v| v["state"] == "read").await.value;
        let transitions = &subject(&doc["read"], HERE, 12)["transitions"];
        assert_eq!(
            *transitions,
            json!({"state":"unknown","reason":"a record of the history could not be read"})
        );
        assert_eq!(doc["read"]["complete"], false);
        // Neither read establishes a complete history. Both can show IDs,
        // including the closing reference on the first page.
        let last = if shows { 301 } else { 212 };
        assert_eq!(
            doc["seen"]["timelines"],
            json!([{"full_repo":HERE,"number":12,"last":last}])
        );
        if shows {
            assert_eq!(seen(&doc), [(12, "risk-high".to_owned(), Some(301))]);
        } else {
            assert!(seen(&doc).is_empty());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_null_row_in_both_reads_leaves_the_closing_references_known() {
    let mut closing = vec![];
    for deleted in [false, true] {
        let mut world = World::new();
        if deleted {
            world.item(41).timeline.insert(0, Value::Null);
        }
        let rig = Rig::unbound(world).await;
        bind(&rig.bus, 40, 12).await;
        let rig = rig.restarted().await;
        let read = rig.read().await;
        assert_eq!(read["complete"], true, "{read:#}");
        assert_eq!(read["closing"]["state"], "known");
        closing.push(read["closing"].clone());
    }
    assert_eq!(closing[0]["references"].as_array().unwrap().len(), 2);
    assert_eq!(closing[0], closing[1]);
}

#[tokio::test(start_paused = true)]
async fn a_closing_reference_that_fails_to_load_once_makes_the_set_unknown() {
    const PAGE: &str = "issues/41/timeline?page=0";
    // The second read shows the reference, or fails.
    for shows in [true, false] {
        let mut world = World::new();
        world.item(41).timeline[0] = Value::Null;
        world.at(PAGE, 2, move |w| {
            if shows {
                w.item(41).timeline[0] = closes(241);
            } else {
                w.down = vec![PAGE];
            }
        });
        let rig = Rig::unbound(world).await;
        bind(&rig.bus, 40, 12).await;
        let rig = rig.restarted().await;
        let read = rig.read().await;
        assert_eq!(
            read["closing"],
            json!({"state":"unknown",
                "reason":"the record of a closing reference could not be read"})
        );
        assert_eq!(read["complete"], false);
        rig.world(|w| {
            w.down.clear();
            w.item(41).timeline[0] = closes(241);
            // A change, so that there is an event to wait for.
            w.edit("closes #12 and closes #41", "2026-12-18T17:00:01Z");
        });
        rig.hook("pull_request", "edited", 40).await;
        let read = rig.current().await["read"].clone();
        assert_eq!(read["complete"], true, "{read:#}");
        assert_eq!(read["closing"]["state"], "known");
        assert!(numbers(&read).contains(&(HERE.to_owned(), 41)));
    }
}
