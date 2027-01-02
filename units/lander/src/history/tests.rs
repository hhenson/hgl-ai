use super::*;
use futures::StreamExt;
use hgl_ai_kit::{About, Draft, hub::memory::MemoryHub};

const BIG: usize = 1 << 20;
const LISTED: usize = 16;
const KEPT: usize = 32;

fn page(page_bytes: usize) -> Figures {
    Figures {
        page_bytes,
        ..Figures::default()
    }
}

/// An event of `kind` for this pull request, at its place.
async fn event(hub: &MemoryHub, kind: &str, pr: u64) -> Message {
    let from = hub.connect(kind.split('.').nth(1).unwrap());
    let about = About {
        repo: Some("demo".into()),
        pr: Some(pr),
        issue: Some(pr + 100),
        ..Default::default()
    };
    let draft = Draft::new(kind, json!({"pr":pr})).about(about);
    let place = from.publish(draft).await.unwrap().place;
    from.read_at(&place).await.unwrap().unwrap()
}

#[tokio::test(start_paused = true)]
async fn an_evidence_page_keeps_the_hub_storage_time() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let original = event(&hub, "evt.forge.pr", 12).await;
    let stored = row(&original);
    let at = original.accepted_at().unwrap();
    assert_eq!(fact(&stored)?.accepted_at(), Some(at));
    let mut legacy = stored;
    legacy.as_object_mut().unwrap().remove("accepted_at");
    assert_eq!(fact(&legacy)?.accepted_at(), None);
    Ok(())
}

async fn load(hub: &MemoryHub) -> History {
    History::open(Arc::new(hub.connect("lander")), &Figures::default())
        .await
        .unwrap()
}

fn target(pr: u64) -> Target<'static> {
    Target {
        repo: "demo",
        issue: pr + 100,
        pr,
        head: "",
        main: "",
    }
}

async fn seen(h: &mut History, pr: u64) -> (Vec<u64>, Vec<(u64, u64)>) {
    let v = h.view(target(pr), Issues::new()).await.unwrap();
    (
        v.events.iter().map(|m| m.place.seq).collect(),
        v.passed.iter().map(|r| (*r.start(), *r.end())).collect(),
    )
}

#[tokio::test]
async fn a_reload_has_each_fact_once_at_its_place_over_several_pages() {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    for (kind, pr) in [
        ("evt.forge.pr", 1),
        ("evt.forge.comment", 1),
        ("evt.forge.pr", 2),
        ("evt.forge.review", 1),
    ] {
        let m = event(&hub, kind, pr).await;
        // Every fact opens a page of its own.
        assert_eq!(h.take(&m, &page(1)).await.unwrap(), is_fact(&m));
        assert!(!h.take(&m, &page(1)).await.unwrap());
    }
    for h in [&mut h, &mut load(&hub).await] {
        assert_eq!((h.through(), h.missing()), (4, &[][..]));
        assert_eq!(seen(h, 1).await, (vec![1, 2, 4], vec![(3, 3)]));
        assert_eq!(seen(h, 2).await, (vec![3], vec![(1, 2), (4, 4)]));
        assert_eq!(h.task_of("demo", 2).await.unwrap(), Some(102));
        assert_eq!(h.task_of("other", 2).await.unwrap(), None);
    }
    let pages = hub.connect("lander").doc_keys(PAGES).await.unwrap();
    assert_eq!(pages.len(), 4);
}

// Observe the exact event_next calls of one recovery and pause its first
// response while the legacy writer advances. Other history reads run normally.
tokio::task_local! {
    pub(crate) static READS_AFTER: (std::cell::RefCell<Vec<u64>>, Arc<tokio::sync::Barrier>);
}

pub(super) async fn decision_read(after: u64) {
    if let Ok(Some(pause)) = READS_AFTER.try_with(|(calls, pause)| {
        let mut calls = calls.borrow_mut();
        calls.push(after);
        (calls.len() == 1).then(|| pause.clone())
    }) {
        pause.wait().await;
        pause.wait().await;
    }
}

#[tokio::test(start_paused = true)]
async fn standby_reads_each_place_once_across_conflicts_and_deferred_views() -> Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let mut active = load(&hub).await;
    let own = Arc::new(hub.connect("lander"));
    let figures = Figures {
        decision_recovery_tries: 2,
        ..Figures::default()
    };
    let coordinator = hub.connect("coordinator");
    let decision = async |id: &str| {
        let draft = Draft::new(DECISION, json!({
            "pr": 1, "repo": "demo", "action": "superseded", "detached_writer_head": "b".repeat(40)
        })).v(2).id(id);
        coordinator.publish(draft).await.unwrap().place
    };
    let first = decision("before").await;
    let second = decision("also-before").await;
    let mut legacy = active.head.clone();
    legacy.writer_decisions = false;
    legacy.through = second.seq;
    active.save_head(legacy).await?;

    let pause = Arc::new(tokio::sync::Barrier::new(2));
    let writer = async {
        pause.wait().await;
        let during = decision("during").await;
        let mut head = active.head.clone();
        head.through = during.seq;
        clock.advance(chrono::Duration::milliseconds(3));
        active.save_head(head).await?;
        // The first attempt has already lost. Race the remaining startup
        // attempt, a delivery reload and the first landing view.
        let first_put = hub.gate(&format!("put:{HEAD}"));
        pause.wait().await;
        first_put.reached().await;
        first_put.open();
        for _ in 1..3 * figures.decision_recovery_tries {
            let gate = hub.gate(&format!("put:{HEAD}"));
            gate.reached().await;
            clock.advance(chrono::Duration::milliseconds(3));
            active.save_head(active.head.clone()).await?;
            gate.open();
        }
        Ok::<_, anyhow::Error>(during)
    };
    let reader = async {
        let mut standby = History::open(own.clone(), &figures).await?;
        assert!(standby.recovery_pending());
        assert_eq!(standby.through(), 3);
        // The first two decisions share a page. The later one needs a second.
        let pages = own.doc_keys(PAGES).await?;
        assert_eq!(pages.len(), 2);
        assert!(own.doc_keys(index::NODES).await?.is_empty());
        standby.refresh(&figures).await?;
        assert!(standby.recovery_pending());
        let result = standby.view(target(1), Issues::new()).await;
        assert!(result.is_err_and(|e| e.is::<NotNow>()));
        assert!(standby.recovery_pending());
        assert_eq!(own.doc_keys(PAGES).await?, pages);
        assert!(own.doc_keys(index::NODES).await?.is_empty());
        assert_eq!(seen(&mut standby, 1).await.0, [first.seq, second.seq, 3]);
        assert_eq!(standby.head.facts, 3);
        assert_eq!(own.doc_keys(PAGES).await?, pages);
        assert_eq!(own.doc_keys(index::NODES).await?.len(), 1);
        assert!(!standby.recovery_pending());
        READS_AFTER.with(|(calls, _)| assert_eq!(*calls.borrow(), [0, 1, 2]));
        Ok::<_, anyhow::Error>(())
    };
    let read = READS_AFTER.scope((Default::default(), pause.clone()), reader);
    let (during, ()) = tokio::try_join!(writer, read)?;
    hub.remove(&during);
    let mut reopened = load(&hub).await;
    assert_eq!(seen(&mut reopened, 1).await.0, [1, 2, during.seq]);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn index_rotation_during_each_traversal_defers_the_upgrade() -> Result<()> {
    rotating_index(false).await
}

#[tokio::test(start_paused = true)]
async fn a_current_head_also_bounds_index_verification() -> Result<()> {
    rotating_index(true).await
}

async fn rotating_index(current: bool) -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let mut active = load(&hub).await;
    let own = Arc::new(hub.connect("lander"));
    let figures = Figures {
        page_bytes: 1,
        evidence_head_pages: 1,
        evidence_index_rows: 2,
        decision_recovery_tries: 2,
        ..Figures::default()
    };
    for _ in 0..4 {
        let m = event(&hub, "evt.forge.comment", 1).await;
        active.take(&m, &figures).await?;
    }
    let mut legacy = active.head.clone();
    legacy.writer_decisions = current;
    active.save_head(legacy).await?;
    let writer = async {
        for _ in 0..figures.decision_recovery_tries {
            // MemoryHub pauses after reading the root and before its children.
            let root = json!(active.head.root);
            let id = root["id"].as_str().unwrap();
            let gate = hub.gate(&format!("get:{}{id}", index::NODES));
            gate.reached().await;
            let m = event(&hub, "evt.forge.comment", 1).await;
            active.take(&m, &figures).await?;
            gate.open();
        }
        Ok::<_, anyhow::Error>(())
    };
    let ((), mut standby) = tokio::try_join!(biased; writer, History::open(own, &figures))?;
    assert!(standby.verify_index);
    assert_eq!(standby.recovery_pending(), !current);
    standby.maintain(&figures).await?;
    assert!(!standby.verify_index);
    assert!(standby.mended().is_none());
    assert_eq!(standby.through(), 6);
    assert_eq!(seen(&mut standby, 1).await.0, [1, 2, 3, 4, 5, 6]);
    assert!(!standby.recovery_pending());
    Ok(())
}

async fn four_decisions(hub: &MemoryHub) -> Result<Vec<Message>> {
    let own = hub.connect("lander");
    let sender = hub.connect("coordinator");
    let mut decisions = Vec::new();
    for n in 1..=4 {
        let body = json!({"action":"superseded","detached_writer_head":"b".repeat(40)});
        let draft = Draft::new(DECISION, body)
            .v(2)
            .id(format!("decision-{n}"))
            .about(About {
                repo: Some("demo".into()),
                issue: Some(101),
                ..Default::default()
            });
        let place = sender.publish(draft).await?.place;
        decisions.push(own.read_at(&place).await?.unwrap());
    }
    Ok(decisions)
}

async fn passed_decisions(hub: &MemoryHub) -> Result<(History, Vec<Message>)> {
    let mut active = load(hub).await;
    let decisions = four_decisions(hub).await?;
    let mut legacy = active.head.clone();
    legacy.writer_decisions = false;
    legacy.through = decisions.last().unwrap().place.seq;
    active.save_head(legacy).await?;
    Ok((active, decisions))
}

#[tokio::test(start_paused = true)]
async fn a_missing_wildcard_page_cannot_delay_retained_decisions_until_a_view() -> Result<()> {
    for startup in [true, false] {
        let (hub, _) = MemoryHub::scripted();
        let (mut active, decisions) = passed_decisions(&hub).await?;
        let own = Arc::new(hub.connect("lander"));
        let place = hub
            .connect("forge")
            .publish(Draft::new("evt.forge.comment", json!({})))
            .await?
            .place;
        let rows = Changes::from([(fact_key("*#*", place.seq), Some(json!("missing")))]);
        let (root, _) = active.index.update(None, rows).await?;
        spoil(&hub, HEAD, |head| {
            head["through"] = json!(place.seq);
            head["root"] = json!(root);
            head["facts"] = json!(1);
            head["indexed"] = json!(1);
            let fields = head.as_object_mut().unwrap();
            fields.remove("writer_decisions");
            fields.remove("archived");
        })
        .await;
        let figures = Figures::default();
        let standby = if startup {
            History::open(own.clone(), &figures).await?
        } else {
            let mut reader = History::saved(own.clone(), &figures).await?;
            reader.maintain(&figures).await?;
            reader
        };
        assert!(standby.verify_index && !standby.head.archived);
        for m in &decisions {
            hub.remove(&m.place);
        }
        let mut saved = History::saved(own, &figures).await?;
        assert!(!saved.recovery_pending());
        let wanted = BTreeSet::from([subject(Some("demo"), Some(101))]);
        assert_eq!(
            saved
                .find(&wanted)
                .await?
                .into_values()
                .map(Arc::unwrap_or_clone)
                .collect::<Vec<_>>(),
            decisions
        );
    }
    Ok(())
}

#[tokio::test]
async fn deferred_upgrade_replaces_lost_and_changed_pages_before_marking() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let (mut active, decisions) = passed_decisions(&hub).await?;
    let own = Arc::new(hub.connect("lander"));
    let figures = Figures {
        page_bytes: 1,
        decision_recovery_tries: 1,
        ..Figures::default()
    };
    let gate = hub.gate(&format!("put:{HEAD}"));
    let writer = async {
        gate.reached().await;
        active.save_head(active.head.clone()).await?;
        gate.open();
        Ok::<_, anyhow::Error>(())
    };
    let (mut standby, ()) = tokio::try_join!(History::open(own.clone(), &figures), writer)?;
    assert!(standby.recovery_pending());
    let pages = own.doc_keys(PAGES).await?;
    assert_eq!(pages.len(), 4);
    let lost = own.doc_get(&pages[0]).await?.unwrap();
    own.doc_delete(&lost.name, lost.revision).await?;
    spoil(&hub, &pages[1], |v| v["facts"] = json!([])).await;
    spoil(&hub, &pages[2], |v| {
        v["facts"][0]["message"]["body"]["action"] = json!("review");
    })
    .await;
    // Only the retained candidates can restore the three damaged pages.
    for m in &decisions {
        hub.remove(&m.place);
    }
    let view = standby.view(target(1), Issues::new()).await?;
    assert_eq!(
        view.events
            .iter()
            .map(|m| (**m).clone())
            .collect::<Vec<_>>(),
        decisions
    );
    assert_eq!(own.doc_keys(PAGES).await?.len(), 6);
    let mut reopened = History::saved(own, &figures).await?;
    assert!(!reopened.recovery_pending());
    assert_eq!(reopened.head.facts, 4);
    assert_eq!(
        reopened
            .view(target(1), Issues::new())
            .await?
            .events
            .iter()
            .map(|m| (**m).clone())
            .collect::<Vec<_>>(),
        decisions
    );
    Ok(())
}

#[tokio::test]
async fn an_ambiguous_marker_write_keeps_the_staged_documents() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    passed_decisions(&hub).await?;
    let own = Arc::new(hub.connect("lander"));
    hub.cut(HEAD, 0);
    let err = History::upgrade_decisions(own.clone(), &Figures::default())
        .await
        .unwrap_err();
    assert!(matches!(
        err.downcast_ref(),
        Some(HubError::Unreachable { .. })
    ));
    assert_eq!(own.doc_keys(PAGES).await?.len(), 1);
    assert_eq!(own.doc_keys(index::NODES).await?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn serving_upgrade_rechecks_a_filled_gap_and_a_rotated_index() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let mut active = load(&hub).await;
    let own = Arc::new(hub.connect("lander"));
    let figures = Figures {
        page_bytes: 1,
        evidence_head_pages: 1,
        ..Figures::default()
    };
    let messages = four_decisions(&hub).await?;
    let mut legacy = active.head.clone();
    legacy.writer_decisions = false;
    legacy.through = 2;
    legacy.missing = vec![(2, 2)];
    active.save_head(legacy).await?;

    let gate = hub.gate(&format!("put:{HEAD}"));
    let writer = async {
        gate.reached().await;
        for m in &messages[1..] {
            active.take(m, &figures).await?;
        }
        assert_eq!(active.head.indexed, 2);
        gate.open();
        Ok::<_, anyhow::Error>(())
    };
    tokio::try_join!(History::upgrade_decisions(own.clone(), &figures), writer)?;
    let mut saved = History::saved(own.clone(), &figures).await?;
    assert!(!saved.recovery_pending());
    assert_eq!((saved.head.indexed, saved.head.facts), (3, 4));
    assert_eq!(seen(&mut saved, 1).await.0, [1, 2, 3, 4]);
    History::upgrade_decisions(own.clone(), &figures).await?;
    assert_eq!(
        own.doc_get(HEAD).await?.unwrap().revision,
        saved.head_revision
    );
    Ok(())
}

#[tokio::test]
async fn upgrade_recovers_an_acknowledged_writer_decision_at_its_original_place() -> Result<()> {
    upgrade_with_decision(None).await
}

#[tokio::test]
async fn unavailable_evt_allows_startup_but_a_fresh_view_must_retry_the_upgrade() -> Result<()> {
    // Fail either the first stream check or the one after reading the decision.
    for after in [0, 1] {
        upgrade_with_decision(Some(after)).await?;
    }
    Ok(())
}

async fn upgrade_with_decision(cut: Option<usize>) -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let own = hub.connect("lander");
    let mut history = load(&hub).await;
    let first = event(&hub, "evt.forge.pr", 1).await;
    history.take(&first, &page(1)).await?;
    let head = "d".repeat(40);
    let about = About {
        head: Some(head.clone()),
        ..first.env.about.clone().unwrap()
    };
    let body = json!({"trigger":0,"rule":"override","action":"superseded",
        "state":"applied","to":null,"candidates":[],"reason":"obsolete branch",
        "override":{"request":"operator-1"},"detached_writer_head":"b".repeat(40)});
    let draft = Draft::new(DECISION, body).v(2).about(about);
    let place = hub.connect("coordinator").publish(draft).await?.place;
    let decision = own.read_at(&place).await?.unwrap();
    // The old reader advanced past the decision without writing a row.
    let mut legacy = json!(history.head);
    legacy["through"] = json!(place.seq);
    legacy.as_object_mut().unwrap().remove("writer_decisions");
    let revision = own.doc_update(HEAD, legacy, history.head_revision).await?;
    let mut given = own.consume("lander", &["evt.>".to_owned()]).await?;
    for _ in 0..2 {
        given.next().await.unwrap()?.ack().await?;
    }
    assert!(own.settled("lander", "lander", &place).await?);
    if let Some(after) = cut {
        hub.cut("stream:EVT", 0); // History::open cannot confirm the saved EVT.
        hub.cut("stream:EVT", after);
    }
    let mut upgraded = load(&hub).await;
    assert!(upgraded.mended().is_none());
    let t = Target {
        head: &head,
        ..target(1)
    };
    if cut.is_some() {
        assert!(!upgraded.head.writer_decisions);
        assert_eq!(upgraded.through(), place.seq);
        let saved = upgraded.of_pull("demo", 1).await?;
        assert_eq!(saved.as_slice(), std::slice::from_ref(&first));
        hub.cut("stream:EVT", 0);
        let failed = upgraded.view_past(t, Issues::new(), None, None).await;
        assert!(failed.is_err_and(|e| e.is::<NotNow>()));
        assert_eq!(own.doc_get(HEAD).await?.unwrap().revision, revision);
        let view = upgraded.view_past(t, Issues::new(), None, None).await?;
        assert_eq!(
            view.events.iter().map(Arc::as_ref).collect::<Vec<_>>(),
            [&first, &decision]
        );
    }
    assert!(upgraded.head.writer_decisions);
    assert!(!upgraded.take(&decision, &page(1)).await?);
    hub.remove(&place);
    let mut reopened = load(&hub).await;
    for h in [&mut upgraded, &mut reopened] {
        let view = h.view(t, Issues::new()).await?;
        assert_eq!(view.through, place.seq);
        assert!(view.passed.is_empty());
        assert_eq!(
            view.events.iter().map(Arc::as_ref).collect::<Vec<_>>(),
            [&first, &decision]
        );
        assert!(crate::contract_read::decided(
            &view.events[1],
            t,
            "superseded"
        ));
        assert_eq!(h.head.facts, 2);
    }
    Ok(())
}

#[tokio::test]
async fn upgrade_leaves_indexed_places_gaps_and_new_deliveries_alone() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let mut history = load(&hub).await;
    let mut figures = page(1);
    figures.evidence_head_pages = 1;
    let decisions = four_decisions(&hub).await?;
    history.take(&decisions[0], &figures).await?;
    history.take(&decisions[2], &figures).await?;
    assert_eq!(history.head.indexed, 1);
    let mut head = history.head.clone();
    head.writer_decisions = false;
    history.save_head(head).await?;
    let mut upgraded = load(&hub).await;
    assert_eq!(upgraded.through(), 3);
    assert_eq!(upgraded.missing(), [(2, 2)]);
    assert_eq!(upgraded.head.facts, 2);
    assert_eq!(seen(&mut upgraded, 1).await.0, [1, 3]);
    assert!(upgraded.take(&decisions[1], &figures).await?);
    assert!(upgraded.take(&decisions[3], &figures).await?);
    assert_eq!(seen(&mut load(&hub).await, 1).await.0, [1, 2, 3, 4]);
    Ok(())
}

/// A contract needs the order of the read and of each request for a review.
#[tokio::test]
async fn only_requests_for_a_read_or_a_review_and_an_operators_step_are_facts() {
    let (hub, _) = MemoryHub::scripted();
    // Only the coordinator may publish one, and this is not about the sender.
    let mut m = event(&hub, "evt.forge.pr", 1).await;
    m.env.kind = DECISION.into();
    for (rule, action, fact) in [
        (READ_RULE, "forward", true),
        ("ready-review", "review", true),
        ("asked", "review", true),
        ("ready-review", "escalate", false),
        ("ready-review", "land", false),
    ] {
        m.body = json!({"rule":rule,"action":action});
        assert_eq!(is_fact(&m), fact, "{rule} {action}");
        assert_eq!(concerns(&m, "demo", 101, 1), fact);
    }
    m.body = json!({"rule":"ready-review","action":"land","override":{"request":"ov-1"}});
    assert!(is_fact(&m) && concerns(&m, "demo", 101, 1));
}

/// A closing issue names neither the task nor the pull request.
#[tokio::test]
async fn the_events_of_a_named_issue_are_kept_in_view_in_any_repository() {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    for (repo, number) in [("demo", 41), ("tools", 41), ("demo", 42)] {
        let draft = Draft::new(
            "evt.forge.issue",
            json!({"kind":"issue-closed","number":number}),
        )
        .id(format!("{repo}-{number}"))
        .about(hgl_ai_kit::About {
            repo: Some(repo.into()),
            ..Default::default()
        });
        let place = hub.connect("forge").publish(draft).await.unwrap().place;
        let m = hub
            .connect("lander")
            .read_at(&place)
            .await
            .unwrap()
            .unwrap();
        h.take(&m, &page(BIG)).await.unwrap();
    }
    let cases = [
        (vec![], vec![]),
        (vec![("demo", 41)], vec![1]),
        (vec![("tools", 41), ("demo", 42)], vec![2, 3]),
    ];
    for (issues, want) in cases {
        let issues = issues.iter().map(|(r, n)| (r.to_string(), *n)).collect();
        let v = h.view(target(1), issues).await.unwrap();
        let places: Vec<_> = v.events.iter().map(|m| m.place.seq).collect();
        assert_eq!(places, want);
    }
}

#[tokio::test]
async fn train_task_needs_a_binding_in_this_visit_and_no_gap_through_the_mark() {
    let (hub, _) = MemoryHub::scripted();
    let lander = hub.connect("lander");
    let mut writer = load(&hub).await;
    let history = writer.publish();
    let forge = hub.connect("forge");
    let tell = |kind: &str, issue| {
        Draft::new("evt.forge.pr", json!({"kind":kind})).about(About {
            repo: Some("demo".into()),
            pr: Some(35),
            head: Some("b".repeat(40)),
            issue,
            ..Default::default()
        })
    };
    let open = forge
        .publish(tell("pull-request-opened", Some(13)))
        .await
        .unwrap()
        .place;
    let sync = forge
        .publish(tell("pull-request-synchronized", None))
        .await
        .unwrap()
        .place;
    let comparison = forge
        .publish(tell("pull-request-read", Some(13)))
        .await
        .unwrap()
        .place;
    let read = forge
        .publish(tell("pull-request-read", None))
        .await
        .unwrap()
        .place;
    let mut bound = crate::attempt::Bound {
        stream: hub::EVENTS.into(),
        subject: "evt.forge.pr".into(),
        created: history.read().made(),
        after: sync.seq,
    };
    let facts = train_pulls(&lander, &history, "demo", 35, &bound)
        .await
        .unwrap();
    let task = |facts: &[Message]| task_through(facts, "demo", 35, u64::MAX).visit_task();
    assert_eq!(task(&facts), None);
    bound.after = read.seq;
    let facts = train_pulls(&lander, &history, "demo", 35, &bound)
        .await
        .unwrap();
    assert_eq!(task(&facts), Some(13));
    hub.remove(&comparison);
    // A same-head read survives. Neither the live tail nor a saved copy
    // with the comparison missing can prove the task.
    assert!(
        train_pulls(&lander, &history, "demo", 35, &bound)
            .await
            .is_err()
    );
    for place in [open, sync, read] {
        let fact = lander.read_at(&place).await.unwrap().unwrap();
        writer.take(&fact, &page(BIG)).await.unwrap();
    }
    assert!(
        train_pulls(&lander, &history, "demo", 35, &bound)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_skipped_place_stays_missing_until_it_is_delivered() {
    let (hub, _) = MemoryHub::scripted();
    let mut all = Vec::new();
    for _ in 0..5 {
        all.push(event(&hub, "evt.forge.pr", 1).await);
    }
    let mut h = load(&hub).await;
    h.take(&all[0], &page(BIG)).await.unwrap();
    h.take(&all[4], &page(BIG)).await.unwrap();
    assert_eq!(h.missing(), [(2, 4)]);
    h.take(&all[2], &page(BIG)).await.unwrap();
    let mut h = load(&hub).await;
    assert_eq!(h.missing(), [(2, 2), (4, 4)]);
    // In neither list, so the judge finds the history incomplete.
    let v = h.view(target(1), Issues::new()).await.unwrap();
    assert!(crate::evidence::complete_originals(&v.events, &v.passed).is_err());
    h.take(&all[1], &page(BIG)).await.unwrap();
    h.take(&all[3], &page(BIG)).await.unwrap();
    assert_eq!((h.through(), h.missing()), (5, &[][..]));
    let v = h.view(target(1), Issues::new()).await.unwrap();
    assert!(crate::evidence::complete_originals(&v.events, &v.passed).is_ok());
}

#[tokio::test]
async fn a_page_written_without_its_head_is_taken_again() {
    for page_bytes in [1, BIG] {
        let (hub, _) = MemoryHub::scripted();
        let first = event(&hub, "evt.forge.pr", 1).await;
        let second = event(&hub, "evt.forge.pr", 1).await;
        let mut h = load(&hub).await;
        h.take(&first, &page(page_bytes)).await.unwrap();
        hub.cut(HEAD, 0);
        h.take(&second, &page(page_bytes)).await.unwrap_err();
        let mut h = load(&hub).await;
        assert_eq!(seen(&mut h, 1).await, (vec![1], vec![]));
        assert!(h.take(&second, &page(page_bytes)).await.unwrap());
        let mut h = load(&hub).await;
        assert_eq!(seen(&mut h, 1).await, (vec![1, 2], vec![]));
    }
}

#[tokio::test]
async fn another_writer_is_a_conflict_and_a_reload_sees_its_facts() {
    let (hub, _) = MemoryHub::scripted();
    let first = event(&hub, "evt.forge.pr", 1).await;
    let second = event(&hub, "evt.forge.pr", 1).await;
    let (mut a, mut b) = (load(&hub).await, load(&hub).await);
    a.take(&first, &page(BIG)).await.unwrap();
    assert!(
        b.take(&first, &page(BIG))
            .await
            .unwrap_err()
            .is::<HubError>()
    );
    let mut b = load(&hub).await;
    assert!(!b.take(&first, &page(BIG)).await.unwrap());
    b.take(&second, &page(BIG)).await.unwrap();
    assert_eq!(seen(&mut b, 1).await, (vec![1, 2], vec![]));
}

#[tokio::test]
async fn an_event_that_names_no_work_concerns_every_change_only_where_its_kind_can() {
    let (hub, _) = MemoryHub::scripted();
    let mut m = event(&hub, "evt.forge.comment", 1).await;
    assert!(concerns(&m, "demo", 101, 1) && concerns(&m, "demo", 1, 9));
    assert!(!concerns(&m, "demo", 102, 2) && !concerns(&m, "other", 101, 1));
    m.env.about = None;
    m.body = json!({});
    assert!(concerns(&m, "demo", 102, 2) && concerns(&m, "other", 1, 1));
    m.body = json!({"task":{"repo":"demo","issue":7}});
    assert!(concerns(&m, "demo", 7, 2) && !concerns(&m, "demo", 8, 2));
    // The judge takes a turn only for the task that it names, and wakes for no other.
    m.env.kind = "evt.bridge.turn".into();
    assert!(is_news(&m) && concerns(&m, "demo", 7, 2));
    m.body = json!({"seat":{"kind":"control","name":"controller"}});
    assert!(is_fact(&m) && !is_news(&m));
    assert!(!concerns(&m, "demo", 7, 2) && !concerns(&m, "other", 1, 1));
    m.env.kind = "evt.builder.built".into();
    m.body = json!({"repo":"demo","purpose":"nightly","id":"build-1"});
    assert!(concerns(&m, "demo", 7, 2));
    assert!(!concerns(&m, "other", 7, 2));
}

#[tokio::test]
async fn two_readers_of_a_full_page_cannot_overwrite_each_other() {
    let (hub, _) = MemoryHub::scripted();
    let mut all = Vec::new();
    for _ in 0..3 {
        all.push(event(&hub, "evt.forge.pr", 1).await);
    }
    let mut a = load(&hub).await;
    a.take(&all[0], &page(1)).await.unwrap();
    let mut stale = load(&hub).await;
    a.take(&all[1], &page(1)).await.unwrap();
    let e = stale.take(&all[2], &page(1)).await.unwrap_err();
    assert!(e.is::<HubError>(), "{e}");
    let mut stale = load(&hub).await;
    assert_eq!(seen(&mut stale, 1).await, (vec![1, 2], vec![]));
    stale.take(&all[2], &page(1)).await.unwrap();
    let mut h = load(&hub).await;
    assert_eq!(seen(&mut h, 1).await, (vec![1, 2, 3], vec![]));
}

#[tokio::test]
async fn a_lost_page_or_fact_is_an_error_and_never_a_passed_place() {
    for gone in [true, false] {
        let (hub, _) = MemoryHub::scripted();
        let mut h = load(&hub).await;
        for _ in 0..2 {
            let m = event(&hub, "evt.forge.review", 1).await;
            h.take(&m, &page(1)).await.unwrap();
        }
        let own = hub.connect("lander");
        let last = format!("{PAGES}{}", h.head.pages.last().unwrap());
        let revision = own.doc_get(&last).await.unwrap().unwrap().revision;
        if gone {
            own.doc_delete(&last, revision).await.unwrap();
        } else {
            let empty = json!({"facts":[]});
            own.doc_update(&last, empty, revision).await.unwrap();
        }
        let e = History::load(Arc::new(own), &Figures::default())
            .await
            .err()
            .unwrap();
        assert!(e.to_string().starts_with("lost evidence"), "{e}");
    }
}

#[tokio::test]
async fn the_time_evt_was_made_is_saved_before_the_first_event_and_kept() {
    let (hub, _) = MemoryHub::scripted();
    let own = hub.connect("lander");
    let made = own.stream_state("evt.>").await.unwrap().created;
    assert_eq!(load(&hub).await.made(), made);
    let saved = own.doc_get(HEAD).await.unwrap().unwrap();
    assert_eq!(saved.value["through"], 0);
    same_evt(&own, made).await.unwrap();

    hub.remake_stream("EVT");
    // Only a start goes over to the new one.
    let h = History::load(Arc::new(hub.connect("lander")), &Figures::default())
        .await
        .unwrap();
    assert_eq!(h.made(), made);
    let e = same_evt(&own, h.made()).await.unwrap_err();
    assert!(e.is::<Remade>(), "{e}");

    let doc = own.doc_get(HEAD).await.unwrap().unwrap();
    let mut value = doc.value;
    value.as_object_mut().unwrap().remove("made");
    own.doc_update(HEAD, value, doc.revision).await.unwrap();
    assert!(
        History::load(Arc::new(own), &Figures::default())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn two_first_starts_agree_on_one_time() {
    let (hub, _) = MemoryHub::scripted();
    let (first, second) = tokio::join!(load(&hub), load(&hub));
    assert_eq!(first.head, second.head);
    // An unread time is an error, and nothing is saved without it.
    let (hub, _) = MemoryHub::scripted();
    hub.cut("stream:EVT", 0);
    let own = hub.connect("lander");
    assert!(
        History::open(Arc::new(own), &Figures::default())
            .await
            .is_err()
    );
    assert!(hub.writes().is_empty());
}

#[tokio::test]
async fn an_evt_made_again_begins_a_new_copy_beside_the_old_one() {
    for stopped in [false, true] {
        let (hub, _) = MemoryHub::scripted();
        let own = hub.connect("lander");
        let mut h = load(&hub).await;
        // Enough that its first facts are in its index.
        for _ in 0..=LISTED {
            let m = event(&hub, "evt.forge.pr", 1).await;
            h.take(&m, &page(1)).await.unwrap();
        }
        assert!(h.head.root.is_some());
        let old = own.doc_get(HEAD).await.unwrap().unwrap().value;
        let mut pages = own.doc_keys(PAGES).await.unwrap();
        let index = "doc.lander.evidence.index.";
        pages.extend(own.doc_keys(index).await.unwrap());
        hub.remake_stream("EVT");
        let first = event(&hub, "evt.forge.review", 2).await;
        if stopped {
            // The old head is kept, and still the one in force.
            hub.cut(HEAD, 0);
            let start = History::open(Arc::new(hub.connect("lander")), &Figures::default()).await;
            assert!(start.is_err());
            assert_eq!(own.doc_get(HEAD).await.unwrap().unwrap().value, old);
            assert_eq!(own.doc_keys(ENDED).await.unwrap().len(), 1);
        }
        let mut new = load(&hub).await;
        assert_eq!((new.through(), new.missing()), (0, &[][..]));
        assert_eq!((new.head.facts, &new.head.root), (0, &None));
        let before = Before {
            made: h.made(),
            through: LISTED as u64 + 1,
        };
        assert_eq!(new.head.before, Some(before));
        let kept = own.doc_keys(ENDED).await.unwrap();
        assert_eq!(kept.len(), 1);
        let kept = own.doc_get(&kept[0]).await.unwrap().unwrap();
        assert_eq!(kept.value, old);
        assert!(new.take(&first, &page(1)).await.unwrap());
        for h in [&mut new, &mut load(&hub).await] {
            assert_eq!(seen(h, 1).await, (vec![], vec![(1, 1)]));
            assert_eq!(h.task_of("demo", 1).await.unwrap(), None);
            assert_eq!(seen(h, 2).await, (vec![1], vec![]));
            let lost = h.lost().unwrap();
            assert!(lost.ranges.is_empty() && lost.seats.is_some());
            assert_eq!(lost.remade, Some(h.made()));
        }
        for page in pages {
            assert!(own.doc_get(&page).await.unwrap().is_some());
        }
    }
}

/// The bridge's stream can have been another one when those events came.
#[tokio::test]
async fn the_time_of_the_seat_documents_speaks_only_for_a_later_loss() {
    for early in [false, true] {
        let (hub, _) = MemoryHub::scripted();
        let mut all = Vec::new();
        let mut h = None;
        if early {
            h = Some(load(&hub).await);
        }
        for _ in 0..5 {
            all.push(event(&hub, "evt.forge.pr", 1).await);
        }
        let mut h = match h {
            Some(h) => h,
            None => load(&hub).await,
        };
        assert!(h.lost().is_none());
        h.take(&all[0], &page(BIG)).await.unwrap();
        h.take(&all[4], &page(BIG)).await.unwrap();
        let lost = h.lost().unwrap();
        assert_eq!(lost.ranges, Vec::from_iter([(2, 4)].map(|(a, b)| a..=b)));
        assert_eq!(lost.seats.is_some(), early);
        // Neither a restart nor another EVT makes up for it.
        assert_eq!(load(&hub).await.lost(), Some(lost));
        hub.remake_stream("EVT");
        for _ in 0..2 {
            let lost = load(&hub).await.lost().unwrap();
            assert_eq!(lost.seats.is_some(), early);
        }
    }
}

#[tokio::test]
async fn a_head_from_before_the_seat_time_gets_it_at_the_next_start() {
    let (hub, _) = MemoryHub::scripted();
    let own = hub.connect("lander");
    let first = event(&hub, "evt.forge.pr", 1).await;
    let mut h = load(&hub).await;
    h.take(&first, &page(BIG)).await.unwrap();
    let doc = own.doc_get(HEAD).await.unwrap().unwrap();
    let mut value = doc.value;
    value.as_object_mut().unwrap().remove("seats").unwrap();
    own.doc_update(HEAD, value, doc.revision).await.unwrap();
    let mut h = load(&hub).await;
    assert_eq!(h.head.seats.unwrap().after, 1);
    assert_eq!(seen(&mut h, 1).await, (vec![1], vec![]));
    // It is saved once: a stream made again since is another one.
    hub.remake_stream("KV_doc_bridge");
    assert_eq!(load(&hub).await.head.seats, h.head.seats);
}

/// The kit gives a message set aside again at the place it had (`unskip`).
#[tokio::test]
async fn a_message_of_an_evt_that_is_gone_is_not_taken() {
    let (hub, _) = MemoryHub::scripted();
    let mut old = Vec::new();
    for _ in 0..3 {
        old.push(event(&hub, "evt.forge.pr", 1).await);
    }
    let mut h = load(&hub).await;
    h.take(&old[0], &page(BIG)).await.unwrap();
    let bare = |m: &Message| Message {
        place: Place::new(hub::EVENTS, m.place.seq),
        ..m.clone()
    };
    // Of this EVT it counts at its place, also where no time was kept.
    assert!(h.take(&bare(&old[1]), &page(BIG)).await.unwrap());

    hub.remake_stream("EVT");
    let mut h = load(&hub).await;
    let refused = async |h: &mut History, m: &Message| {
        let e = h.take(m, &page(BIG)).await.unwrap_err().to_string();
        assert!(e.contains("not shown to be of the EVT"), "{e}");
    };
    // Its place is empty yet, and then another event's.
    let mut new = Vec::new();
    for _ in 0..4 {
        for m in [&old[2], &bare(&old[2])] {
            refused(&mut h, m).await;
        }
        new.push(event(&hub, "evt.forge.pr", 2).await);
    }
    assert_eq!((h.through(), h.missing()), (0, &[][..]));
    for m in &new {
        assert!(h.take(m, &page(BIG)).await.unwrap());
        refused(&mut h, &old[2]).await;
    }
    for h in [&mut h, &mut load(&hub).await] {
        assert_eq!((h.through(), h.missing()), (4, &[][..]));
        assert_eq!(seen(h, 1).await.0, Vec::<u64>::new());
        assert_eq!(seen(h, 2).await.0, vec![1, 2, 3, 4]);
    }
}

/// hgl-ai#3776. Each fact has a page of its own here.
#[tokio::test]
async fn full_pages_are_put_away_and_every_fact_stays_at_its_place() {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    let count = 3 * LISTED as u64;
    let mut late = None;
    for seq in 1..=count {
        // Pull request 1 has the first place and the last, 2 all others.
        let pr = if seq == 1 || seq == count { 1 } else { 2 };
        let m = event(&hub, "evt.forge.pr", pr).await;
        // One place comes only after its neighbours were put away.
        match seq {
            2 => late = Some(m),
            _ => assert!(h.take(&m, &page(1)).await.unwrap()),
        }
    }
    assert_eq!(h.missing(), [(2, 2)]);
    h.take(&late.unwrap(), &page(1)).await.unwrap();
    assert!(h.head.pages.len() <= LISTED && h.recent.len() <= LISTED);
    assert_eq!(h.head.indexed + h.recent.len() as u64, count);
    assert_eq!(h.read.len(), 0);
    for w in hub.writes().iter().filter(|w| w.name == HEAD) {
        assert!(w.value.to_string().len() < 2048, "{}", w.value);
    }
    for h in [&mut h, &mut load(&hub).await] {
        assert_eq!((h.through(), h.missing()), (count, &[][..]));
        let want = (vec![1, count], vec![(2, count - 1)]);
        assert_eq!(seen(h, 1).await, want);
        // Only the page of the first was read again.
        assert_eq!(h.read.len(), 1);
        let of_2 = h.of_pull("demo", 2).await.unwrap();
        let places: Vec<_> = of_2.iter().map(|m| m.place.seq).collect();
        assert_eq!(places, (2..count).collect::<Vec<_>>());
        assert!(h.read.len() <= KEPT);
        assert_eq!(h.task_of("demo", 1).await.unwrap(), Some(101));
        for seq in [1, 2, count] {
            let place = Place::new(hub::EVENTS, seq);
            let own = hub.connect("lander");
            let m = own.read_at(&place).await.unwrap().unwrap();
            assert!(!h.take(&m, &page(1)).await.unwrap());
        }
    }
}

/// Fill enough pages that all earlier facts are in the index.
async fn put_away_all(hub: &MemoryHub, h: &mut History) {
    for _ in 0..=LISTED {
        let m = event(hub, "evt.forge.comment", 9).await;
        h.take(&m, &page(1)).await.unwrap();
    }
}

/// The head of a copy made before there was an index names all its pages.
#[tokio::test]
async fn a_long_list_of_pages_is_put_away_in_steps() {
    let (hub, _) = MemoryHub::scripted();
    let count = 3 * LISTED as u64;
    let mut pages = Vec::new();
    let own = hub.connect("lander");
    for _ in 0..count {
        let m = event(&hub, "evt.forge.pr", 1).await;
        let id = hub::new_id();
        let value = json!({"facts": [row(&m)]});
        own.doc_create(&format!("{PAGES}{id}"), value)
            .await
            .unwrap();
        pages.push(id);
    }
    let made = own.stream_state("evt.>").await.unwrap().created;
    let head = json!({"made":made,"through":count,"missing":[],"pages":pages,"facts":count});
    own.doc_create(HEAD, head).await.unwrap();
    let mut h = load(&hub).await;
    for step in 1..=3 {
        let m = event(&hub, "evt.forge.pr", 1).await;
        h.take(&m, &page(1)).await.unwrap();
        assert_eq!(h.head.indexed, step * LISTED as u64);
        let all: Vec<_> = (1..=count + step).collect();
        assert_eq!(seen(&mut h, 1).await, (all.clone(), vec![]));
        h = load(&hub).await;
        assert_eq!(seen(&mut h, 1).await, (all, vec![]));
    }
}

#[tokio::test]
async fn a_place_in_the_index_that_its_page_lacks_is_an_error() {
    for case in ["gone", "empty", "twice", "changed"] {
        let (hub, _) = MemoryHub::scripted();
        let mut h = load(&hub).await;
        for _ in 0..2 {
            let m = event(&hub, "evt.forge.review", 1).await;
            h.take(&m, &page(BIG)).await.unwrap();
        }
        let first = format!("{PAGES}{}", h.head.pages[0]);
        put_away_all(&hub, &mut h).await;
        assert!(h.head.indexed >= 2);
        let own = hub.connect("lander");
        let doc = own.doc_get(&first).await.unwrap().unwrap();
        let mut rows = doc.value["facts"].as_array().unwrap().clone();
        match case {
            "empty" => rows.clear(),
            // As many rows as before, and the second place is not among them.
            "twice" => rows[1] = rows[0].clone(),
            "changed" => {
                let mut other = rows[0].clone();
                other["message"]["body"]["pr"] = json!(3);
                rows.push(other);
            }
            _ => {}
        }
        if case == "gone" {
            own.doc_delete(&first, doc.revision).await.unwrap();
        } else {
            let value = json!({"facts": rows});
            own.doc_update(&first, value, doc.revision).await.unwrap();
        }
        let mut h = load(&hub).await;
        let e = h.view(target(1), Issues::new()).await.err().unwrap();
        let want = match case {
            "gone" => "lost evidence page",
            "twice" => "lost evidence at EVT 2",
            "changed" => "conflicting evidence at EVT 1",
            _ => "lost evidence at EVT 1",
        };
        assert!(e.to_string().starts_with(want), "{case}: {e}");
        // Another change does not rest on that page.
        assert!(h.view(target(5), Issues::new()).await.is_ok());
    }
}

/// hgl-ai#5255: an override goes on without a task that cannot be read, and not in another EVT.
#[tokio::test]
async fn a_lost_page_does_not_hide_that_evt_was_made_again() {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    let m = event(&hub, "evt.forge.pr", 1).await;
    h.take(&m, &page(1)).await.unwrap();
    let first = format!("{PAGES}{}", h.head.pages[0]);
    put_away_all(&hub, &mut h).await;
    let own = hub.connect("lander");
    let doc = own.doc_get(&first).await.unwrap().unwrap();
    own.doc_delete(&first, doc.revision).await.unwrap();
    let mut writer = load(&hub).await;
    let history = writer.publish();
    let e = task_now(&own, &history, "demo", 1).await.unwrap_err();
    assert!(!e.is::<Remade>(), "{e:#}");
    assert!(format!("{e:#}").contains("lost evidence page"), "{e:#}");
    hub.remake_stream("EVT");
    let e = task_now(&own, &history, "demo", 1).await.unwrap_err();
    assert!(e.is::<Remade>(), "{e:#}");
}

#[tokio::test]
async fn an_open_pull_request_is_found_in_the_index_until_it_is_over() {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    let forge = hub.connect("forge");
    let tell = async |pr: u64, kind: &str| {
        let about = About {
            repo: Some("demo".into()),
            pr: Some(pr),
            ..Default::default()
        };
        let draft = Draft::new("evt.forge.pr", json!({"kind":kind})).about(about);
        let place = forge.publish(draft).await.unwrap().place;
        forge.read_at(&place).await.unwrap().unwrap()
    };
    for (pr, kind) in [
        (1, "pull-request-opened"),
        (2, "pull-request-opened"),
        (3, "pull-request-opened"),
        (2, "pull-request-closed"),
    ] {
        h.take(&tell(pr, kind).await, &page(1)).await.unwrap();
    }
    put_away_all(&hub, &mut h).await;
    let mut h = load(&hub).await;
    let told = h.told("demo", &[]).await.unwrap();
    assert_eq!(told, [(1, Some(1)), (3, Some(3))].into());
    assert!(h.told("other", &[]).await.unwrap().is_empty());
    // A visit is still kept for the closed one, and none was told of 8.
    let told = h.told("demo", &[2, 8]).await.unwrap();
    assert_eq!(told, [(1, Some(1)), (2, None), (3, Some(3))].into());
    // A late read does not open it again. A close counts at once.
    for (pr, kind) in [(2, "pull-request-read"), (3, "pull-request-merged")] {
        h.take(&tell(pr, kind).await, &page(1)).await.unwrap();
    }
    let want: BTreeMap<_, _> = [(1, Some(1)), (2, None), (3, None)].into();
    assert_eq!(h.told("demo", &[]).await.unwrap(), want);
    put_away_all(&hub, &mut h).await;
    let told = h.told("demo", &[]).await.unwrap();
    assert_eq!(told, [(1, Some(1))].into());
}

/// An event can carry a repository name of any size, once for each number.
#[tokio::test]
async fn a_long_name_makes_no_large_document_of_the_index() {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    let long = "x".repeat(400 << 10);
    let body = json!({"repo":long,"number":1,"pr":2,"issue":3});
    let forge = hub.connect("forge");
    let place = forge.publish(Draft::new("evt.forge.pr", body)).await;
    let place = place.unwrap().place;
    let m = forge.read_at(&place).await.unwrap().unwrap();
    h.take(&m, &page(BIG)).await.unwrap();
    put_away_all(&hub, &mut h).await;
    for w in hub.writes() {
        if w.name.starts_with("doc.lander.evidence.index.") {
            assert!(w.value.to_string().len() < 64 << 10);
        }
    }
    let t = Target {
        repo: &long,
        ..target(2)
    };
    let mut h = load(&hub).await;
    let v = h.view(t, Issues::new()).await.unwrap();
    assert_eq!(v.events.iter().map(Arc::as_ref).collect::<Vec<_>>(), [&m]);
}

/// A fact can only be judged if the index leads to it.
#[tokio::test]
async fn the_index_finds_each_fact_that_concerns_a_change() {
    let (hub, _) = MemoryHub::scripted();
    let mut m = event(&hub, "evt.forge.comment", 1).await;
    let about = m.env.about.clone();
    for (repo, body) in [
        (Some("demo"), json!({"pr":1})),
        (Some("demo"), json!({"number":101})),
        (Some("Demo"), json!({"number":1})),
        (Some("other"), json!({"seat":{"repo":"demo","issue":101}})),
        (None, json!({"task":{"issue":101}})),
        (None, json!({"repo":"demo"})),
        (None, json!({"repo":"demo","number":1})),
        (None, json!({})),
    ] {
        m.env.about = about.clone().filter(|_| repo.is_some()).map(|mut a| {
            (a.repo, a.pr, a.issue) = (repo.map(str::to_owned), None, None);
            a
        });
        m.body = body;
        let wanted: Vec<_> = [Some("demo"), None]
            .into_iter()
            .flat_map(|r| [Some(101), Some(1), None].map(|n| subject(r, n)))
            .collect();
        let found = subjects(&m).iter().any(|s| wanted.contains(s));
        assert!(found, "{:?}", m.body);
        assert_eq!(concerns(&m, "demo", 101, 1), repo != Some("Demo"));
    }
}

/// Change a document as a fault would.
async fn spoil(hub: &MemoryHub, name: &str, change: impl FnOnce(&mut Value)) {
    let own = hub.connect("lander");
    let mut doc = own.doc_get(name).await.unwrap().unwrap();
    change(&mut doc.value);
    let written = own.doc_update(name, doc.value, doc.revision).await;
    written.unwrap();
}

/// Places 1, 3 and 5 are facts of pull request 1, the others of no kind that counts.
/// The hub no longer has the first two.
async fn aged(hub: &MemoryHub) -> History {
    aged_after(hub, 0).await
}

/// [aged], where EVT held so many of them before the lander first ran.
async fn aged_after(hub: &MemoryHub, early: usize) -> History {
    let kinds = ["evt.forge.pr", "evt.forge.other"].into_iter().cycle();
    let mut kinds = kinds.take(5);
    let mut all = Vec::new();
    for kind in kinds.by_ref().take(early) {
        all.push(event(hub, kind, 1).await);
    }
    let mut h = load(hub).await;
    for kind in kinds {
        all.push(event(hub, kind, 1).await);
    }
    for m in &all {
        h.take(m, &page(1)).await.unwrap();
    }
    for seq in 1..=2 {
        hub.remove(&Place::new(hub::EVENTS, seq));
    }
    h
}

async fn kept(hub: &MemoryHub) -> Vec<Value> {
    let own = hub.connect("lander");
    let mut all = Vec::new();
    let names = own.doc_keys("doc.lander.unread.evidence.").await.unwrap();
    for name in names {
        all.push(own.doc_get(&name).await.unwrap().unwrap().value);
    }
    all
}

/// hgl-ai#4478.
#[tokio::test]
async fn an_unreadable_head_is_made_anew_from_the_pages_and_evt() {
    let (hub, _) = MemoryHub::scripted();
    let old = aged(&hub).await;
    spoil(&hub, HEAD, |head| head["pages"] = json!("gone")).await;
    let raw = hub.connect("lander").doc_get(HEAD).await.unwrap().unwrap();
    assert!(
        History::load(Arc::new(hub.connect("lander")), &Figures::default())
            .await
            .is_err()
    );
    // It stops after the old value is kept, and the next start goes on.
    hub.cut(HEAD, 0);
    let start = History::open(Arc::new(hub.connect("lander")), &Figures::default()).await;
    assert!(start.is_err());
    let mut h = load(&hub).await;
    assert!(h.mended().unwrap().1.contains("invalid evidence head"));
    assert_eq!(kept(&hub).await, [raw.value]);
    // The page has place 1. Nothing shows what place 2 held.
    assert_eq!((h.through(), h.missing()), (5, &[(2, 2)][..]));
    assert_eq!(seen(&mut h, 1).await, (vec![1, 3, 5], vec![(4, 4)]));
    assert_eq!(h.head.pages.len(), 3);
    assert_eq!(h.head.seats, old.head.seats);
    assert!(h.lost().unwrap().seats.is_some());
    // The work goes on, also over the next start.
    let m = event(&hub, "evt.forge.pr", 1).await;
    assert!(h.take(&m, &page(1)).await.unwrap());
    let mut h = load(&hub).await;
    assert!(h.mended().is_none());
    assert_eq!(seen(&mut h, 1).await, (vec![1, 3, 5, 6], vec![(4, 4)]));
}

#[tokio::test]
async fn a_place_that_the_old_head_missed_stays_missing() {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    let mut all = Vec::new();
    for _ in 0..3 {
        all.push(event(&hub, "evt.forge.pr", 1).await);
    }
    h.take(&all[0], &page(BIG)).await.unwrap();
    h.take(&all[2], &page(BIG)).await.unwrap();
    spoil(&hub, HEAD, |head| head["facts"] = json!("two")).await;
    let mut h = load(&hub).await;
    assert_eq!(h.missing(), [(2, 2)]);
    assert!(h.take(&all[1], &page(BIG)).await.unwrap());
    let mut h = load(&hub).await;
    assert_eq!(seen(&mut h, 1).await, (vec![1, 2, 3], vec![]));
}

#[tokio::test]
async fn without_its_time_only_what_evt_still_has_counts() {
    let (hub, _) = MemoryHub::scripted();
    let old = aged(&hub).await;
    spoil(&hub, HEAD, |head| head["made"] = json!(1)).await;
    let mut h = load(&hub).await;
    assert_eq!(h.made(), old.made());
    assert_eq!(h.missing(), [(1, 2)]);
    assert_eq!(seen(&mut h, 1).await, (vec![3, 5], vec![(4, 4)]));
    // The pages show that EVT is still the same.
    assert_eq!((h.head.before, h.head.seats), (None, old.head.seats));
    // Nor does the old page count at a later repair.
    spoil(&hub, HEAD, |head| head["pages"] = json!(1)).await;
    let mut h = load(&hub).await;
    assert_eq!(h.missing(), [(1, 2)]);
    assert_eq!(seen(&mut h, 1).await, (vec![3, 5], vec![(4, 4)]));
}

#[tokio::test]
async fn an_evt_that_nothing_shows_to_be_the_same_counts_as_made_again() {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    for _ in 0..3 {
        let m = event(&hub, "evt.forge.pr", 1).await;
        h.take(&m, &page(BIG)).await.unwrap();
    }
    hub.remake_stream("EVT");
    event(&hub, "evt.forge.pr", 2).await;
    spoil(&hub, HEAD, |head| *head = json!("gone")).await;
    // The second repair knows of it by what the first one kept.
    for _ in 0..2 {
        let mut h = load(&hub).await;
        assert_eq!((h.through(), h.missing()), (1, &[][..]));
        assert_eq!(seen(&mut h, 1).await.0, Vec::<u64>::new());
        assert_eq!(seen(&mut h, 2).await.0, [1]);
        let lost = h.lost().unwrap();
        assert!(lost.remade.is_some() && lost.seats.is_none());
        spoil(&hub, HEAD, |head| *head = json!("gone again")).await;
    }
}

/// A new time of the bridge's stream would be a false proof.
#[tokio::test]
async fn a_lost_head_is_made_anew_without_the_time_of_the_seat_documents() {
    let (hub, _) = MemoryHub::scripted();
    aged(&hub).await;
    let own = hub.connect("lander");
    let revision = own.doc_get(HEAD).await.unwrap().unwrap().revision;
    own.doc_delete(HEAD, revision).await.unwrap();
    for _ in 0..2 {
        let mut h = load(&hub).await;
        assert_eq!(seen(&mut h, 1).await.0, [3, 5]);
        assert!(h.lost().unwrap().seats.is_none());
        assert_eq!(h.lacks_seats(), None);
    }
    assert!(kept(&hub).await.is_empty());
}

#[tokio::test]
async fn the_places_of_a_lost_page_are_read_again_or_missing() {
    // Of the pages of places 1, 3 and 5: the hub still has the last two places.
    for (at, facts, missing) in [
        (0, vec![3, 5], (1, 2)),
        (1, vec![1, 3, 5], (2, 2)),
        (2, vec![1, 3, 5], (2, 2)),
    ] {
        for gone in [true, false] {
            let (hub, _) = MemoryHub::scripted();
            let old = aged(&hub).await;
            let name = format!("{PAGES}{}", old.head.pages[at]);
            if gone {
                let own = hub.connect("lander");
                let revision = own.doc_get(&name).await.unwrap().unwrap().revision;
                own.doc_delete(&name, revision).await.unwrap();
            } else {
                spoil(&hub, &name, |page| page["facts"] = json!([{"seq":"x"}])).await;
            }
            let mut h = load(&hub).await;
            assert!(h.mended().is_some());
            assert_eq!(h.missing(), [missing], "{at} {gone}");
            assert_eq!(seen(&mut h, 1).await, (facts.clone(), vec![(4, 4)]));
            assert_eq!(h.head.seats, old.head.seats);
            assert!(load(&hub).await.mended().is_none());
        }
    }
}

#[tokio::test]
async fn no_page_of_an_evt_that_is_gone_counts_in_a_head_made_anew() {
    let (hub, clock) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    // Enough that only the index of the old head names its first page.
    for _ in 0..=LISTED {
        let m = event(&hub, "evt.forge.pr", 1).await;
        h.take(&m, &page(1)).await.unwrap();
    }
    // A reader that lost left this page, which no head names.
    let stray = event(&hub, "evt.forge.pr", 1).await;
    let name = format!("{PAGES}{}", hub::new_id());
    let own = hub.connect("lander");
    let stray_page = json!({"facts": [row(&stray)]});
    own.doc_create(&name, stray_page).await.unwrap();
    clock.advance(chrono::Duration::seconds(60));
    hub.remake_stream("EVT");
    let mut h = load(&hub).await;
    let count = LISTED as u64 + 4;
    for _ in 0..count {
        let m = event(&hub, "evt.forge.pr", 2).await;
        h.take(&m, &page(1)).await.unwrap();
    }
    for seq in 1..count {
        hub.remove(&Place::new(hub::EVENTS, seq));
    }
    let before = h.head.before;
    assert!(before.is_some());
    spoil(&hub, HEAD, |head| head["pages"] = json!(1)).await;
    let mut h = load(&hub).await;
    assert_eq!(h.head.before, before);
    assert_eq!((h.through(), h.missing()), (count, &[][..]));
    assert_eq!(seen(&mut h, 1).await.0, Vec::<u64>::new());
    assert_eq!(seen(&mut h, 2).await.0, (1..=count).collect::<Vec<_>>());
    // All but the last ones are in a new index already.
    assert_eq!(h.head.indexed, count - LISTED as u64);
    let m = event(&hub, "evt.forge.pr", 2).await;
    h.take(&m, &page(1)).await.unwrap();
    assert_eq!(h.head.indexed, count);
    let mut h = load(&hub).await;
    assert_eq!(seen(&mut h, 2).await.0, (1..=count + 1).collect::<Vec<_>>());
}

/// The old head had read the places that are missing now. While no fact is lost with it,
/// they held none, and a later change still lands.
#[tokio::test]
async fn the_time_of_the_seat_documents_holds_for_places_that_the_old_head_had_read() {
    for (lost_page, holds) in [(None, true), (Some(1), true), (Some(0), false)] {
        let (hub, _) = MemoryHub::scripted();
        let old = aged_after(&hub, 2).await;
        let seats = old.lost().is_none().then_some(old.head.seats).flatten();
        let seats = seats.unwrap();
        assert_eq!(seats.after, 2);
        match lost_page {
            None => spoil(&hub, HEAD, |head| head["pages"] = json!(1)).await,
            Some(at) => {
                let name = format!("{PAGES}{}", old.head.pages[at]);
                spoil(&hub, &name, |page| page["facts"] = json!(1)).await;
            }
        }
        let h = load(&hub).await;
        assert!(h.mended().is_some());
        let lost = h.lost().unwrap();
        assert_eq!(*lost.ranges[0].start() == 2, holds);
        let want = holds.then_some(seats.made);
        assert_eq!(lost.seats, want, "{lost_page:?}");
        // A later start and a later repair say the same.
        assert_eq!(load(&hub).await.lost().unwrap().seats, want);
        spoil(&hub, HEAD, |head| head["pages"] = json!(1)).await;
        assert_eq!(load(&hub).await.lost().unwrap().seats, want);
    }
}

#[tokio::test]
async fn a_repair_that_stops_after_it_named_the_old_pages_ends_the_same() {
    let (hub, _) = MemoryHub::scripted();
    let old = aged(&hub).await;
    spoil(&hub, HEAD, |head| head["made"] = json!(1)).await;
    hub.cut(HEAD, 0);
    let own = Arc::new(hub.connect("lander"));
    assert!(
        History::open(own.clone(), &Figures::default())
            .await
            .is_err()
    );
    // As if it had stopped before it wrote any new page.
    for name in own.doc_keys(PAGES).await.unwrap() {
        if !old.head.pages.iter().any(|id| name.ends_with(id)) {
            let revision = own.doc_get(&name).await.unwrap().unwrap().revision;
            own.doc_delete(&name, revision).await.unwrap();
        }
    }
    let mut h = load(&hub).await;
    assert_eq!((h.head.before, h.head.seats), (None, old.head.seats));
    assert_eq!(h.missing(), [(1, 2)]);
    assert_eq!(seen(&mut h, 1).await.0, [3, 5]);
}

/// No page tells of the copy, but the hub knows what the lander acknowledged.
#[tokio::test]
async fn a_lost_head_without_a_page_is_no_first_start() {
    for acknowledged in [false, true] {
        let (hub, _) = MemoryHub::scripted();
        event(&hub, "evt.forge.other", 1).await;
        let own = hub.connect("lander");
        let all = ["evt.>".to_owned()];
        let mut given = own.consume("lander", &all).await.unwrap();
        let first = given.next().await.unwrap().unwrap();
        if acknowledged {
            first.ack().await.unwrap();
        }
        let h = load(&hub).await;
        assert_eq!(h.mended().is_some(), acknowledged);
        assert_eq!(h.through(), u64::from(acknowledged));
        assert_eq!(h.head.seats.is_some(), !acknowledged);
    }
}

/// The kit gives a failed read as [HubError::Invalid] too.
#[test]
fn an_error_of_the_hub_rebuilds_nothing() {
    let failed = anyhow::Error::from(HubError::Invalid("reading failed".into()));
    assert!(!unread::is_unreadable(&failed));
    assert!(!unread::is_unreadable(&failed.context("a page")));
    assert!(unread::is_unreadable(&anyhow::anyhow!(
        "invalid evidence head"
    )));
}

/// Each place without a fact is a range of its own here: 2 and 4 from before the time was
/// saved, 6, 8 and 10 from after that.
#[tokio::test]
async fn facts_given_up_for_a_small_head_break_no_proof_of_a_later_place() {
    for (most, missing, facts, holds) in [
        (5, vec![(2, 2), (4, 4), (6, 6), (8, 8), (10, 10)], 6, true),
        (4, vec![(2, 2), (4, 4), (6, 8), (10, 10)], 5, true),
        (3, vec![(2, 2), (4, 4), (6, 10)], 4, true),
        // Only here the fact at place 3 goes too.
        (2, vec![(2, 8), (10, 10)], 3, false),
    ] {
        let (hub, _) = MemoryHub::scripted();
        let mut all = Vec::new();
        let mut h = None;
        for seq in 1..=11 {
            let kind = match seq % 2 {
                1 => "evt.forge.pr",
                _ => "evt.forge.other",
            };
            all.push(event(&hub, kind, 1).await);
            if seq == 4 {
                h = Some(load(&hub).await);
            }
        }
        let mut h = h.unwrap();
        for m in &all {
            h.take(m, &page(1)).await.unwrap();
        }
        let seats = h.head.seats.unwrap();
        assert_eq!(seats.after, 4);
        for m in &all[..10] {
            hub.remove(&m.place);
        }
        spoil(&hub, HEAD, |head| head["pages"] = json!(1)).await;
        let own: Arc<dyn Hub> = Arc::new(hub.connect("lander"));
        let why = anyhow::anyhow!("invalid evidence head");
        let custom = Figures {
            evidence_missing_ranges: most,
            ..Figures::default()
        };
        mend::mend(&own, &why, &custom).await.unwrap();
        let want = holds.then_some(seats.made);
        // The next repair, within the usual limit, finds the same.
        for _ in 0..2 {
            let h = load(&hub).await;
            assert_eq!(h.missing(), missing, "{most}");
            assert_eq!(h.head.facts, facts, "{most}");
            assert_eq!(h.lost().unwrap().seats, want, "{most}");
            spoil(&hub, HEAD, |head| head["pages"] = json!(1)).await;
        }
    }
}

/// hgl-ai#4713. By its counts alone such a head is whole.
#[tokio::test]
async fn a_head_with_facts_in_an_index_without_a_root_is_made_anew() {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    let m = event(&hub, "evt.forge.pr", 1).await;
    h.take(&m, &page(1)).await.unwrap();
    put_away_all(&hub, &mut h).await;
    let through = h.through();
    spoil(&hub, HEAD, |head| {
        head.as_object_mut().unwrap().remove("root").unwrap();
    })
    .await;
    let own = Arc::new(hub.connect("lander"));
    let e = History::load(own, &Figures::default()).await.err().unwrap();
    assert!(e.to_string().starts_with("lost evidence"), "{e}");
    let mut h = load(&hub).await;
    assert!(h.mended().is_some());
    assert_eq!((h.through(), h.missing()), (through, &[][..]));
    assert_eq!(seen(&mut h, 1).await, (vec![1], vec![(2, through)]));
    assert_eq!(h.task_of("demo", 1).await.unwrap(), Some(101));
    assert!(load(&hub).await.mended().is_none());
}

/// hgl-ai#4713. The running lander reloads after a delivery that it could not save.
#[tokio::test]
async fn a_lost_or_changed_index_is_made_anew_and_later_pages_are_put_away() {
    for gone in [true, false] {
        let (hub, _) = MemoryHub::scripted();
        let mut h = load(&hub).await;
        let m = event(&hub, "evt.forge.pr", 1).await;
        h.take(&m, &page(1)).await.unwrap();
        put_away_all(&hub, &mut h).await;
        let own = hub.connect("lander");
        let root = json!(h.head.root)["id"].as_str().unwrap().to_owned();
        let name = format!("doc.lander.evidence.index.{root}");
        if gone {
            let revision = own.doc_get(&name).await.unwrap().unwrap().revision;
            own.doc_delete(&name, revision).await.unwrap();
        } else {
            spoil(&hub, &name, |node| *node = json!({"rows":{}})).await;
        }
        // As after a restart: nothing of the index is in memory.
        let mut h = History::load(Arc::new(hub.connect("lander")), &Figures::default())
            .await
            .unwrap();
        for _ in h.head.pages.len()..LISTED {
            let m = event(&hub, "evt.forge.comment", 9).await;
            assert!(h.take(&m, &page(1)).await.unwrap());
        }
        let failed = event(&hub, "evt.forge.comment", 9).await;
        let e = h.take(&failed, &page(1)).await.unwrap_err();
        assert!(e.to_string().starts_with("lost evidence"), "{e}");
        let mut h = History::reload(Arc::new(own), &Figures::default())
            .await
            .unwrap();
        assert!(h.mended().unwrap().1.contains("lost evidence"));
        assert!(h.missing().is_empty());
        // The repair read EVT to its tail, and this one with it.
        assert!(!h.take(&failed, &page(1)).await.unwrap());
        put_away_all(&hub, &mut h).await;
        let mut h = load(&hub).await;
        assert!(h.mended().is_none());
        assert_eq!(seen(&mut h, 1).await, (vec![1], vec![(2, h.through())]));
    }
}

/// hgl-ai#4713. A head that named them all would pass the hub's limit for a document.
#[tokio::test]
async fn a_head_made_anew_names_few_pages_and_finds_each_fact() {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    let count = 3 * LISTED as u64;
    for seq in 1..=count {
        let m = event(&hub, "evt.forge.pr", 1 + seq % 2).await;
        h.take(&m, &page(1)).await.unwrap();
    }
    spoil(&hub, HEAD, |head| head["pages"] = json!(1)).await;
    let mut h = load(&hub).await;
    assert!(h.mended().is_some());
    for h in [&mut h, &mut load(&hub).await] {
        assert_eq!(h.head.pages.len(), LISTED);
        assert_eq!(h.head.indexed, count - LISTED as u64);
        assert_eq!((h.through(), h.missing()), (count, &[][..]));
        for pr in [1, 2] {
            let want: Vec<_> = (1..=count).filter(|seq| 1 + seq % 2 == pr).collect();
            assert_eq!(seen(h, pr).await.0, want);
            assert_eq!(h.task_of("demo", pr).await.unwrap(), Some(pr + 100));
        }
    }
}

/// Make all pages as an earlier lander wrote them: they do not say their EVT.
async fn untag(hub: &MemoryHub) {
    for name in hub.connect("lander").doc_keys(PAGES).await.unwrap() {
        spoil(hub, &name, |page| {
            page.as_object_mut().unwrap().remove("made");
        })
        .await;
    }
}

/// hgl-ai#4713. The page of the reader that lost has another fact at the same place, and the
/// time of its envelope does not tell the two streams apart.
#[tokio::test]
async fn a_stray_page_of_an_evt_made_again_displaces_no_fact() {
    // `ahead`: by how many seconds the clock of its sender was.
    for (says, ahead) in [(true, 0), (false, 0), (true, 2), (false, 2)] {
        let (hub, clock) = MemoryHub::scripted();
        let start = hub.connect("lander").clock().now();
        let (mut a, mut b) = (load(&hub).await, load(&hub).await);
        clock.advance(chrono::Duration::seconds(ahead));
        let old = event(&hub, "evt.forge.pr", 1).await;
        a.take(&old, &page(1)).await.unwrap();
        assert!(b.take(&old, &page(1)).await.unwrap_err().is::<HubError>());
        let own = hub.connect("lander");
        let pages = own.doc_keys(PAGES).await.unwrap();
        assert_eq!(pages.len(), 2);
        if !says {
            untag(&hub).await;
        }
        clock.set(start + chrono::Duration::milliseconds(100));
        hub.remake_stream("EVT");
        let mut h = load(&hub).await;
        for _ in 0..2 {
            let m = event(&hub, "evt.forge.pr", 2).await;
            assert!(m.env.time.timestamp() <= old.env.time.timestamp());
            h.take(&m, &page(1)).await.unwrap();
        }
        hub.remove(&Place::new(hub::EVENTS, 1));
        spoil(&hub, HEAD, |head| head["pages"] = json!(1)).await;
        let mut h = load(&hub).await;
        assert!(h.mended().is_some());
        assert_eq!(h.missing(), &[][..], "{says} {ahead}");
        assert_eq!(seen(&mut h, 1).await.0, Vec::<u64>::new());
        assert_eq!(seen(&mut h, 2).await.0, [1, 2]);
    }
}

/// hgl-ai#4713. All facts are of the second in which EVT was made again, and the hub has only
/// the last one yet.
#[tokio::test]
async fn pages_of_an_earlier_lander_count_where_the_head_or_its_index_names_them() {
    let put_away = LISTED as u64;
    let count = put_away + 4;
    for index_gone in [true, false] {
        let (hub, _) = MemoryHub::scripted();
        let mut h = load(&hub).await;
        let m = event(&hub, "evt.forge.pr", 1).await;
        h.take(&m, &page(1)).await.unwrap();
        hub.remake_stream("EVT");
        let mut h = load(&hub).await;
        for _ in 0..count {
            let m = event(&hub, "evt.forge.pr", 2).await;
            h.take(&m, &page(1)).await.unwrap();
        }
        assert_eq!((h.head.indexed, h.head.pages.len()), (put_away, 4));
        untag(&hub).await;
        for seq in 1..count {
            hub.remove(&Place::new(hub::EVENTS, seq));
        }
        // The root of the index is lost, or the page of the second place after it.
        let (name, missing) = if index_gone {
            let root = json!(h.head.root)["id"].as_str().unwrap().to_owned();
            (format!("doc.lander.evidence.index.{root}"), (1, put_away))
        } else {
            let seq = put_away + 2;
            (format!("{PAGES}{}", h.head.pages[1]), (seq, seq))
        };
        let own = hub.connect("lander");
        let revision = own.doc_get(&name).await.unwrap().unwrap().revision;
        own.doc_delete(&name, revision).await.unwrap();
        let lost = missing.0..=missing.1;
        let want: Vec<_> = (1..=count).filter(|seq| !lost.contains(seq)).collect();
        // The second repair has a head that names no page, and the new pages say their EVT.
        for _ in 0..2 {
            let mut h = load(&hub).await;
            assert!(h.mended().is_some());
            assert_eq!(h.missing(), [missing]);
            assert_eq!(seen(&mut h, 1).await.0, Vec::<u64>::new());
            assert_eq!(seen(&mut h, 2).await.0, want);
            spoil(&hub, HEAD, |head| head["pages"] = json!(1)).await;
        }
    }
}
#[tokio::test]
async fn evidence_head_pages_index_rows_and_caches_follow_figures() {
    let defaults = Figures::default();
    assert_eq!(defaults.evidence_head_pages, LISTED);
    assert_eq!(defaults.evidence_page_cache, KEPT);
    let custom = Figures {
        page_bytes: 1,
        evidence_head_pages: 4,
        evidence_page_cache: 2,
        evidence_index_rows: 3,
        evidence_index_cache: 2,
        ..defaults
    };
    let (hub, _) = MemoryHub::scripted();
    let own = Arc::new(hub.connect("lander"));
    let mut h = History::open(own, &custom).await.unwrap();
    for seq in 1..=10 {
        let m = event(&hub, "evt.forge.pr", 1).await;
        assert!(h.take(&m, &custom).await.unwrap());
        if seq == 4 {
            assert_eq!((h.head.pages.len(), h.head.indexed), (4, 0));
        } else if seq == 5 {
            assert_eq!((h.head.pages.len(), h.head.indexed), (1, 4));
        }
    }
    assert_eq!((h.head.pages.len(), h.head.indexed), (2, 8));
    for w in hub.writes() {
        if w.name.starts_with("doc.lander.evidence.index.") {
            index::assert_node_size(&w.value, 3);
        }
    }
    assert_eq!(seen(&mut h, 1).await.0, (1..=10).collect::<Vec<_>>());
    assert!(h.read.len() <= 2);
    // Live cache resize shrinks and disables caching without losing facts.
    let nocache = Figures {
        evidence_page_cache: 0,
        evidence_index_cache: 0,
        ..custom
    };
    h.configure(&nocache);
    assert_eq!(h.read.len(), 0);
    assert_eq!(seen(&mut h, 1).await.0, (1..=10).collect::<Vec<_>>());
    assert_eq!(h.read.len(), 0);
}

#[tokio::test]
async fn rebuilt_evidence_honors_page_bytes_head_pages_index_rows_and_missing_ranges() {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    for _ in 0..10 {
        let m = event(&hub, "evt.forge.pr", 1).await;
        h.take(&m, &page(BIG)).await.unwrap();
    }
    // All 10 facts sit in one page. Spoiling it forces `mend::write_pages` to rewrite from EVT.
    assert_eq!(h.head.pages.len(), 1);
    let page_name = format!("{PAGES}{}", h.head.pages[0]);
    spoil(&hub, &page_name, |p| p["facts"] = json!("bad")).await;
    let custom = Figures {
        page_bytes: 1,
        evidence_head_pages: 3,
        evidence_index_rows: 3,
        evidence_index_cache: 2,
        evidence_page_cache: 2,
        ..Figures::default()
    };
    let before = hub.writes().len();
    let own = Arc::new(hub.connect("lander"));
    let mut h = History::reload(own, &custom).await.unwrap();
    assert!(h.mended().is_some());
    // `page_bytes = 1` puts each rebuilt fact on its own page; the head keeps 3 and indexes 7.
    assert_eq!((h.head.pages.len(), h.head.indexed), (3, 7));
    for w in hub.writes().into_iter().skip(before) {
        if w.name.starts_with("doc.lander.evidence.index.") {
            index::assert_node_size(&w.value, 3);
        }
    }
    assert_eq!(seen(&mut h, 1).await.0, (1..=10).collect::<Vec<_>>());
    assert!(h.read.len() <= 2);

    // Reloading with a lower `evidence_missing_ranges` coalesces missing ranges through `History::reload`.
    let (hub2, _) = MemoryHub::scripted();
    let mut h2 = load(&hub2).await;
    for seq in 1..=9 {
        let kind = match seq % 2 {
            1 => "evt.forge.pr",
            _ => "evt.forge.other",
        };
        let m = event(&hub2, kind, 1).await;
        h2.take(&m, &page(1)).await.unwrap();
    }
    for seq in 1..=8 {
        hub2.remove(&Place::new(hub::EVENTS, seq));
    }
    spoil(&hub2, HEAD, |head| head["pages"] = json!(1)).await;
    let limited = Figures {
        evidence_missing_ranges: 2,
        ..Figures::default()
    };
    let h2 = History::reload(Arc::new(hub2.connect("lander")), &limited)
        .await
        .unwrap();
    assert_eq!(h2.missing(), [(2, 6), (8, 8)]);
}

/// hgl-ai#5254.
#[tokio::test]
async fn a_page_with_conflicting_rows_is_not_reused_when_mended() {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    for _ in 0..3 {
        let m = event(&hub, "evt.forge.pr", 1).await;
        h.take(&m, &page(BIG)).await.unwrap();
    }
    let page = format!("{PAGES}{}", h.head.pages[0]);
    put_away_all(&hub, &mut h).await;
    hub.remove(&Place::new(hub::EVENTS, 1));
    hub.remove(&Place::new(hub::EVENTS, 2));
    // Add a second, conflicting decodable row at the aged-out EVT 1.
    spoil(&hub, &page, |doc| {
        let rows = doc["facts"].as_array_mut().unwrap();
        let mut alt = rows[0].clone();
        alt["message"]["body"]["pr"] = json!(99);
        rows.push(alt);
    })
    .await;
    spoil(&hub, HEAD, |head| head["pages"] = json!(1)).await;
    let mut h = load(&hub).await;
    assert!(h.mended().is_some());
    assert_eq!(h.missing(), [(1, 1)]);
    assert_eq!(seen(&mut h, 1).await, (vec![2, 3], vec![(4, h.through())]));
    // Once the rewritten page is in the index too, reading it still succeeds.
    put_away_all(&hub, &mut h).await;
    let mut h = load(&hub).await;
    assert_eq!(seen(&mut h, 1).await, (vec![2, 3], vec![(4, h.through())]));
}

/// hgl-ai#5259. The hub has none of the places that the lander acknowledged.
#[tokio::test]
async fn a_lost_head_is_no_first_start_where_the_acknowledged_places_aged_out() {
    // How many of three places were acknowledged, and how many are gone.
    for (acknowledged, gone, begun) in [
        (0, 0, false),
        (0, 2, false),
        (0, 3, false),
        (1, 2, true),
        (2, 2, true),
        (3, 3, true),
    ] {
        let (hub, _) = MemoryHub::scripted();
        let own = hub.connect("lander");
        let mut places = Vec::new();
        for _ in 0..3 {
            places.push(event(&hub, "evt.forge.pr", 1).await.place);
        }
        let all = ["evt.>".to_owned()];
        let mut given = own.consume("lander", &all).await.unwrap();
        for _ in 0..acknowledged {
            given.next().await.unwrap().unwrap().ack().await.unwrap();
        }
        for place in &places[..gone] {
            hub.remove(place);
        }
        let h = load(&hub).await;
        let case = format!("{acknowledged} {gone}");
        assert_eq!(h.mended().is_some(), begun, "{case}");
        assert_eq!(h.head.seats.is_some(), !begun, "{case}");
        if begun {
            assert_eq!(h.missing(), [(1, gone as u64)], "{case}");
            assert!(h.lost().unwrap().seats.is_none(), "{case}");
        }
    }
}

/// hgl-ai#5259. EVT was made again, and nothing else tells of the evidence that is gone.
#[tokio::test]
async fn any_other_document_of_the_lander_shows_that_it_ran_before() {
    for name in ["dispatch.demo", "visits.demo", "byhand.demo"] {
        let (hub, _) = MemoryHub::scripted();
        let own = hub.connect("lander");
        let name = format!("doc.lander.{name}");
        own.doc_create(&name, json!({})).await.unwrap();
        hub.remake_stream("EVT");
        event(&hub, "evt.forge.pr", 1).await;
        let h = load(&hub).await;
        assert!(h.mended().is_some(), "{name}");
        let lost = h.lost().unwrap();
        assert!(lost.remade.is_some() && lost.seats.is_none(), "{name}");
    }
}

/// hgl-ai#5259. The second repair lists the pages while the head of the first is not written.
#[tokio::test]
async fn a_repair_that_loses_gives_up_no_page_of_the_one_that_won() {
    let (hub, _) = MemoryHub::scripted();
    aged(&hub).await;
    spoil(&hub, HEAD, |head| head["made"] = json!(1)).await;
    let point = format!("put:{HEAD}");
    let (first, second) = (hub.gate(&point), hub.gate(&point));
    let won = |hub: &MemoryHub| {
        let mut writes = hub.writes().into_iter();
        writes.any(|w| w.name == HEAD && w.value["rebuilt"].is_string())
    };
    let later = async {
        first.reached().await;
        let order = async {
            second.reached().await;
            first.open();
            hub.until(won).await;
            second.open();
        };
        tokio::join!(load(&hub), order).0
    };
    let (a, b) = tokio::join!(load(&hub), later);
    assert!(a.mended().is_some() && b.mended().is_none());
    assert_eq!(a.head, b.head);
    // Only the pages have the facts from now on.
    for seq in 3..=5 {
        hub.remove(&Place::new(hub::EVENTS, seq));
    }
    spoil(&hub, HEAD, |head| head["pages"] = json!(1)).await;
    let mut h = load(&hub).await;
    assert!(h.mended().is_some());
    assert_eq!(h.missing(), [(1, 2), (4, 4)]);
    assert_eq!(seen(&mut h, 1).await, (vec![3, 5], vec![]));
}

/// hgl-ai#5259. The facts and their count fit such a head.
#[tokio::test]
async fn a_head_whose_missing_places_are_not_in_order_is_made_anew() {
    for (damaged, want) in [
        (json!([[4, 4], [2, 2]]), vec![(2, 2), (4, 4)]),
        (json!([[2, 2], [2, 2], [4, 4]]), vec![(2, 2), (4, 4)]),
        (json!([[0, 2], [4, 4]]), vec![(1, 2), (4, 4)]),
        (json!([[2, 2], [4, 9]]), vec![(2, 2), (4, 5)]),
        // The hub no longer has place 2.
        (json!([[2, 1], [4, 4]]), vec![(2, 2), (4, 4)]),
    ] {
        let (hub, _) = MemoryHub::scripted();
        let mut h = load(&hub).await;
        for seq in 1..=5 {
            let m = event(&hub, "evt.forge.pr", 1).await;
            if seq % 2 == 1 {
                h.take(&m, &page(BIG)).await.unwrap();
            }
        }
        assert_eq!(h.missing(), [(2, 2), (4, 4)]);
        hub.remove(&Place::new(hub::EVENTS, 2));
        spoil(&hub, HEAD, |head| head["missing"] = damaged.clone()).await;
        let own = Arc::new(hub.connect("lander"));
        let e = History::load(own, &Figures::default()).await.err().unwrap();
        assert!(e.to_string().contains("not in order"), "{e}");
        let h = load(&hub).await;
        assert!(h.mended().is_some());
        assert_eq!(h.missing(), want, "{damaged}");
        let ranges: Vec<_> = want.iter().map(|&(a, b)| a..=b).collect();
        assert_eq!(h.lost().unwrap().ranges, ranges, "{damaged}");
        assert!(load(&hub).await.mended().is_none());
    }
}

/// hgl-ai#5259. A turn of the old EVT from before the bridge's stream was made is in none of
/// its documents, and the facts that told of it are of the old copy. `early`: how many seconds
/// before that stream it came.
#[tokio::test]
async fn the_time_of_the_seat_documents_passes_to_a_new_evt_only_if_they_have_every_turn() {
    for (early, unreadable) in [
        (Some(60), false),
        (Some(60), true),
        // Equal times do not show which came first.
        (Some(0), false),
        (Some(0), true),
        (None, false),
        (None, true),
    ] {
        let (hub, clock) = MemoryHub::scripted();
        let minute = chrono::Duration::seconds(60);
        clock.advance(minute);
        let mut all = Vec::new();
        if let Some(early) = early {
            all.push(event(&hub, "evt.bridge.turn", 1).await);
            clock.advance(chrono::Duration::seconds(early));
        }
        // It is made after EVT, as an installation does too.
        hub.remake_stream("KV_doc_bridge");
        clock.advance(minute);
        all.push(event(&hub, "evt.forge.pr", 1).await);
        let mut h = load(&hub).await;
        for m in &all {
            h.take(m, &page(BIG)).await.unwrap();
        }
        let seats = h.head.seats.unwrap();
        assert_eq!(seats.after, all.len() as u64);
        assert!(h.lost().is_none());
        hub.remake_stream("EVT");
        if unreadable {
            spoil(&hub, HEAD, |head| head["pages"] = json!(1)).await;
        }
        let want = early.is_none().then_some(seats.made);
        // The same holds for one more EVT.
        for _ in 0..2 {
            let h = load(&hub).await;
            assert_eq!(h.lost().unwrap().seats, want, "{early:?} {unreadable}");
            hub.remake_stream("EVT");
        }
    }
}

/// hgl-ai#5259. Both streams and the event have one time.
#[tokio::test]
async fn a_bridge_stream_as_old_as_evt_is_not_shown_to_be_older() {
    let (hub, _) = MemoryHub::scripted();
    let m = event(&hub, "evt.bridge.turn", 1).await;
    let mut h = load(&hub).await;
    h.take(&m, &page(BIG)).await.unwrap();
    assert_eq!(h.head.seats.unwrap().made, h.made());
    hub.remake_stream("EVT");
    assert!(load(&hub).await.lost().unwrap().seats.is_none());
}

/// hgl-ai#5259. The first event read is then of another EVT than the state before it.
#[tokio::test]
async fn an_evt_made_again_while_the_seat_time_is_read_gives_none() {
    let (hub, clock) = MemoryHub::scripted();
    let own = hub.connect("lander");
    event(&hub, "evt.bridge.turn", 1).await;
    clock.advance(chrono::Duration::seconds(60));
    hub.remake_stream("KV_doc_bridge");
    clock.advance(chrono::Duration::seconds(60));
    let bridge = own.stream_state(loss::SEATS).await.unwrap();
    let evt = own.stream_state("evt.>").await.unwrap();
    let read = async || seats_of(&own, evt.created, &bridge, &evt).await.unwrap();
    assert!(!read().await.unwrap().older);
    hub.remake_stream("EVT");
    event(&hub, "evt.forge.pr", 1).await;
    assert_eq!(read().await, None);
}

/// hgl-ai#5259. An earlier lander let the time pass, whatever the old EVT had held.
#[tokio::test]
async fn a_seat_time_that_an_earlier_lander_let_pass_counts_no_more() {
    for (unreadable, again) in [(false, false), (true, false), (false, true), (true, true)] {
        let (hub, _) = MemoryHub::scripted();
        load(&hub).await;
        hub.remake_stream("EVT");
        let h = load(&hub).await;
        assert!(h.lost().unwrap().seats.is_some());
        spoil(&hub, HEAD, |head| {
            let seats = head["seats"].as_object_mut().unwrap();
            assert_eq!(seats.remove("older"), Some(json!(true)));
            assert_eq!(seats["after"], 0);
            if unreadable {
                head["pages"] = json!(1);
            }
        })
        .await;
        if again {
            hub.remake_stream("EVT");
        }
        // A later start and a later EVT say the same.
        for _ in 0..2 {
            let h = load(&hub).await;
            assert!(h.lost().unwrap().seats.is_none(), "{unreadable} {again}");
        }
        hub.remake_stream("EVT");
        assert!(load(&hub).await.lost().unwrap().seats.is_none());
    }
}

/// hgl-ai#5390.
#[tokio::test]
async fn whole_through_stops_before_a_missing_range_and_is_none_after_a_remake() {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    let made = h.made();
    assert_eq!(h.whole_through(), Some((made, 0)));
    let mut all = Vec::new();
    for _ in 0..5 {
        all.push(event(&hub, "evt.forge.pr", 1).await);
    }
    for m in &all[..3] {
        h.take(m, &page(BIG)).await.unwrap();
    }
    assert_eq!(h.whole_through(), Some((made, 3)));
    // Skipping place 4 leaves a gap at (4, 4), so only 1..=3 are whole.
    h.take(&all[4], &page(BIG)).await.unwrap();
    assert_eq!((h.through(), h.missing()), (5, &[(4, 4)][..]));
    assert_eq!(h.whole_through(), Some((made, 3)));
    // Filling place 4 makes 1..=5 whole again.
    h.take(&all[3], &page(BIG)).await.unwrap();
    assert_eq!(h.whole_through(), Some((made, 5)));
    // Once EVT is remade, an earlier EVT is lost, so no prefix is whole.
    hub.remake_stream("EVT");
    let mut next = load(&hub).await;
    let m = event(&hub, "evt.forge.pr", 1).await;
    next.take(&m, &page(BIG)).await.unwrap();
    assert_eq!((next.through(), next.missing()), (1, &[][..]));
    assert_eq!(next.whole_through(), None);

    // A gap starting at place 1 leaves 0 places whole.
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    let made = h.made();
    let _first = event(&hub, "evt.forge.pr", 1).await;
    let second = event(&hub, "evt.forge.pr", 1).await;
    h.take(&second, &page(BIG)).await.unwrap();
    assert_eq!(h.missing(), [(1, 1)]);
    assert_eq!(h.whole_through(), Some((made, 0)));
}

async fn legacy_control(hub: &MemoryHub) -> Result<(History, Figures, Value)> {
    let figures = Figures {
        page_bytes: 1,
        evidence_head_pages: 1,
        ..Figures::default()
    };
    let mut h = History::open(Arc::new(hub.connect("lander")), &figures).await?;
    let bridge = hub.connect("bridge");
    let body = json!({"seat":{"kind":"control","name":"controller"}});
    let place = bridge
        .publish(Draft::new("evt.bridge.turn", body))
        .await?
        .place;
    let control = bridge.read_at(&place).await?.unwrap();
    assert!(h.take(&control, &figures).await?);
    h.take(&event(hub, "evt.forge.comment", 1).await, &figures)
        .await?;
    assert_eq!(h.head.indexed, 1);
    assert_eq!(seen(&mut h, 1).await.0, [2]);
    assert_eq!(h.read.len(), 0);

    // Restore the former wildcard mapping.
    let mut legacy = h.head.clone();
    legacy.archived = false;
    let archive = fact_key("archive", 1);
    let page = h.index.get(legacy.root.as_ref(), &archive).await?.unwrap();
    let changes = Changes::from([(archive, None), (fact_key("*#*", 1), Some(page.clone()))]);
    let (root, old) = h.index.update(legacy.root.as_ref(), changes).await?;
    legacy.root = root;
    h.save_head(legacy).await?;
    h.index.forget(old).await;
    Ok((h, figures, page))
}

#[tokio::test(start_paused = true)]
async fn a_late_reader_cannot_replace_the_migrated_root_at_the_same_evt_position() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let (mut history, _, _) = legacy_control(&hub).await?;
    let published = history.publish();
    let mut old = published.read();
    history.archive_controls().await?;
    let mut current = published.read();
    assert_eq!(old.through(), current.through());
    assert_ne!(old.head.root, current.head.root);

    let key = subject(None, None);
    let keys = BTreeSet::from([key.clone()]);
    assert!(current.find(&keys).await?.is_empty());
    assert!(old.find(&keys).await?.contains_key(&1));
    let shared = current.shared.lock().unwrap();
    assert_eq!(Some(&shared[&key].root), current.head.root.as_ref());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_control_turn_stays_archived_without_a_page_read_for_a_judgement() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let (mut h, figures, page) = legacy_control(&hub).await?;
    let archive = fact_key("archive", 1);
    let mut standby = History::saved(Arc::new(hub.connect("lander")), &figures).await?;
    assert!(load(&hub).await.head.archived);
    // One reader cached the retired node and loses the head write.
    // The other has to read the node and finds it gone.
    for reader in [&mut h, &mut standby] {
        reader.maintain(&figures).await?;
        assert!(reader.verify_index);
        reader.maintain(&figures).await?;
        assert!(reader.head.archived && !reader.verify_index);
    }
    let mut reopened = load(&hub).await;
    assert_eq!(
        reopened
            .data
            .index
            .get(reopened.data.head.root.as_ref(), &archive)
            .await?,
        Some(page)
    );
    assert_eq!(seen(&mut reopened, 1).await.0, [2]);
    assert_eq!(reopened.read.len(), 0);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_losing_rollover_leaves_only_the_winners_index() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let own = Arc::new(hub.connect("lander"));
    let figures = Figures {
        page_bytes: 1,
        evidence_head_pages: 1,
        ..Figures::default()
    };
    let mut winner = History::open(own.clone(), &figures).await?;
    winner
        .take(&event(&hub, "evt.forge.comment", 1).await, &figures)
        .await?;
    let mut loser = History::load(own.clone(), &figures).await?;
    let next = event(&hub, "evt.forge.comment", 1).await;
    winner.take(&next, &figures).await?;
    let nodes = own.doc_keys(index::NODES).await?;
    let err = loser.take(&next, &figures).await.unwrap_err();
    assert!(matches!(
        err.downcast_ref(),
        Some(HubError::Conflict { .. })
    ));
    assert_eq!(own.doc_keys(index::NODES).await?, nodes);
    assert_eq!(seen(&mut load(&hub).await, 1).await.0, [1, 2]);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn deferred_check_survives_read_failure_and_reports_a_rebuild_once() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let own = hub.connect("lander");
    let figures = Figures {
        page_bytes: 1,
        evidence_head_pages: 1,
        ..Figures::default()
    };
    let mut active = load(&hub).await;
    for _ in 0..2 {
        active
            .take(&event(&hub, "evt.forge.comment", 1).await, &figures)
            .await?;
    }
    let key = own.doc_keys(index::NODES).await?.pop().unwrap();
    hub.reads("reader", &[HEAD.into(), format!("{PAGES}>")]);
    let mut standby = History::saved(Arc::new(hub.connect("reader")), &figures).await?;
    standby.verify_index = true;
    standby.maintain(&figures).await?;
    assert!(standby.verify_index);
    assert!(
        hub.refused_reads()
            .contains(&("reader".into(), key.clone()))
    );
    let rev = own.doc_get(&key).await?.unwrap().revision;
    own.doc_delete(&key, rev).await?;
    standby.hub = Arc::new(own);
    standby.maintain(&figures).await?;
    assert!(!standby.verify_index);
    let registry = unread::Mended::default();
    standby.report_mend(&registry);
    assert!(standby.mended().is_none());
    assert!(registry.lines().iter().any(|line| line.contains(HEAD)));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn stale_single_delivery_cannot_erase_a_published_batch() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let mut active = load(&hub).await;
    let first = event(&hub, "evt.forge.pr", 1).await;
    active.take(&first, &page(BIG)).await?;
    let second = event(&hub, "evt.forge.pr", 2).await;
    let third = event(&hub, "evt.forge.pr", 3).await;
    let batch = Figures {
        evidence_batch: 2,
        ..page(BIG)
    };
    let gate = hub.gate(&format!("put:{HEAD}"));
    let read_between_writes = async {
        gate.reached().await;
        let stale = load(&hub).await;
        gate.open();
        stale
    };
    let (published, mut stale) = tokio::join!(active.take(&second, &batch), read_between_writes);
    assert!(published?);
    assert_eq!(active.through(), 3);
    assert_eq!(stale.through(), 1);
    let error = stale.take(&second, &page(BIG)).await.unwrap_err();
    assert!(matches!(error.downcast_ref(), Some(HubError::Conflict { key, .. }) if key == HEAD));

    // Load without repair or any replay from EVT.
    let mut reopened = History::load(Arc::new(hub.connect("lander")), &batch).await?;
    assert_eq!(reopened.head.facts, 3);
    for pr in 1..=3 {
        assert_eq!(seen(&mut reopened, pr).await.0, [pr]);
    }
    assert!(!reopened.take(&third, &batch).await?);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn interrupted_batch_is_replayed_once_and_respects_a_new_page_limit() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let mut h = load(&hub).await;
    let first = event(&hub, "evt.forge.pr", 1).await;
    h.take(&first, &page(BIG)).await?;
    let second = event(&hub, "evt.forge.pr", 2).await;
    let third = event(&hub, "evt.forge.pr", 3).await;
    let fourth = event(&hub, "evt.forge.pr", 4).await;
    let mut figures = Figures {
        evidence_batch: 3,
        ..page(BIG)
    };
    hub.cut(HEAD, 0);
    assert!(h.take(&second, &figures).await.is_err());
    let mut h = load(&hub).await;
    assert_eq!(h.through(), 1);
    assert!(seen(&mut h, 3).await.0.is_empty());
    // The interrupted page stays sealed. Only the second row goes on the new page.
    figures.page_bytes = serde_json::to_vec(&page_of(h.made(), &[row(&second)]))?.len();
    h.take(&second, &figures).await?;
    assert_eq!(h.through(), 2);
    assert_eq!(h.head.pages.len(), 2);
    assert_eq!(h.page_size, figures.page_bytes);
    figures.page_bytes = BIG;
    h.take(&third, &figures).await?;
    assert_eq!(h.through(), 4);
    let mut h = load(&hub).await;
    let before = hub.writes().len();
    assert!(!h.take(&fourth, &figures).await?);
    for pr in 1..=4 {
        assert_eq!(seen(&mut h, pr).await.0, [pr]);
    }
    assert_eq!(h.head.facts, 4);
    assert_eq!(hub.writes().len(), before);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn control_migration_preserves_an_append_on_the_same_index() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let mut active = load(&hub).await;
    let mut head = active.head.clone();
    head.archived = false;
    active.save_head(head).await?;
    let mut standby = History::saved(Arc::new(hub.connect("lander")), &page(BIG)).await?;
    let first = event(&hub, "evt.forge.pr", 1).await;
    let second = event(&hub, "evt.forge.pr", 2).await;
    active.take(&second, &page(BIG)).await?;
    standby.archive_controls().await?;
    assert!(standby.head.archived);
    assert_eq!(standby.missing(), [(1, 1)]);
    standby.take(&first, &page(BIG)).await?;
    let mut reopened = load(&hub).await;
    assert_eq!(seen(&mut reopened, 2).await.0, [2]);
    assert_eq!(seen(&mut reopened, 1).await.0, [1]);
    Ok(())
}

/// An event about the change, another risk document or an unread place each end a minimum
/// tier. News of other work does not.
#[tokio::test(start_paused = true)]
async fn a_minimum_tier_stands_only_on_what_was_judged() -> Result<()> {
    use crate::{risk::At, standing::Minimum};
    let (bus, _) = MemoryHub::scripted();
    let (forge, lander) = (bus.connect("forge"), bus.connect("lander"));
    let judged = event(&bus, "evt.forge.pr", 40).await.place.seq;
    let mut h = load(&bus).await;
    h.take(
        &lander
            .read_at(&Place::new(hub::EVENTS, judged))
            .await?
            .unwrap(),
        &page(BIG),
    )
    .await?;
    let view = h.view(target(40), Issues::new()).await?;
    let mut risk = At::with_closing_issue();
    risk.revision = forge.doc_create(&risk.key, json!({"n":1})).await?;
    let minimum = Minimum {
        tier: 3,
        main: String::new(),
        risk,
    };
    let stands = async |tail: u64| minimum.stands(&lander, &mut view.onward(), tail).await;
    assert!(stands(judged).await?);
    let other = event(&bus, "evt.forge.pr", 41).await.place.seq;
    assert!(stands(other).await?);
    let label = event(&bus, "evt.forge.pr", 40).await.place.seq;
    assert!(!stands(label).await?);
    assert!(stands(label + 1).await.is_err());
    // The judgement keeps its own view, so a decision still sees the news.
    assert_eq!(view.through, judged);
    let (key, at) = (&minimum.risk.key, minimum.risk.revision);
    forge.doc_update(key, json!({"n":2}), at).await?;
    assert!(stands(other).await.is_err());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_cold_page_pins_the_old_root_while_the_writer_and_other_readers_advance() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let own = hub.connect("lander");
    let mut writer = load(&hub).await;
    let figures = Figures {
        evidence_head_pages: 1,
        evidence_index_cache: 0,
        ..page(1)
    };
    let first = event(&hub, "evt.forge.pr", 1).await;
    writer.take(&first, &figures).await?;
    let id = &writer.head.pages[0];
    let cold = hub.gate(&format!("get:{PAGES}{id}"));
    writer
        .take(&event(&hub, "evt.forge.pr", 2).await, &figures)
        .await?;
    let published = writer.publish();
    let mut old = published.read();
    let root = serde_json::to_value(&old.head.root)?;
    let name = format!("{}{}", index::NODES, root["id"].as_str().unwrap());
    let mut another = old.clone();
    let read = async move {
        assert_eq!(old.of_pull("demo", 1).await?, [first]);
        assert_eq!(old.through(), 2);
        Ok::<_, anyhow::Error>(())
    };
    let advance = async {
        cold.reached().await;
        let mut same = published.read();
        {
            let mut pending = std::pin::pin!(same.of_pull("demo", 1));
            assert!(futures::poll!(&mut pending).is_pending());
        }
        assert_eq!(same.page_reads, 0);
        for pr in [3, 4] {
            writer
                .take(&event(&hub, "evt.forge.pr", pr).await, &figures)
                .await?;
        }
        let mut latest = published.read();
        assert_eq!(latest.through(), 4);
        assert_eq!(latest.of_pull("demo", 2).await?.len(), 1);
        assert!(own.doc_get(&name).await?.is_some());
        cold.open();
        Ok(())
    };
    tokio::try_join!(read, advance)?;
    writer.maintain(&figures).await?;
    assert!(own.doc_get(&name).await?.is_some());
    assert!(another.of_pull("demo", 3).await?.is_empty());
    assert_eq!(another.of_pull("demo", 1).await?.len(), 1);
    assert_eq!(another.page_reads, 0);
    drop(another);
    writer.maintain(&figures).await?;
    assert!(own.doc_get(&name).await?.is_none());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_pending_page_is_shared_even_after_eviction_or_with_caching_disabled() -> Result<()> {
    for capacity in [1, 0] {
        let (hub, _) = MemoryHub::scripted();
        let mut writer = load(&hub).await;
        let figures = Figures {
            evidence_head_pages: 1,
            evidence_page_cache: capacity,
            ..page(1)
        };
        let first = event(&hub, "evt.forge.pr", 1).await;
        writer.take(&first, &figures).await?;
        let id = writer.head.pages[0].clone();
        for pr in [2, 3] {
            writer
                .take(&event(&hub, "evt.forge.pr", pr).await, &figures)
                .await?;
        }
        let published = writer.publish();
        let cold = hub.gate(&format!("get:{PAGES}{id}"));
        let mut a = published.read();
        let mut b = published.read();
        let mut again = published.read();
        let mut read = std::pin::pin!(a.of_pull("demo", 1));
        assert!(futures::poll!(&mut read).is_pending());
        cold.reached().await;
        assert_eq!(b.of_pull("demo", 2).await?.len(), 1);
        assert_eq!(b.read.len(), capacity);
        {
            let mut shared = std::pin::pin!(again.of_pull("demo", 1));
            assert!(futures::poll!(&mut shared).is_pending());
            cold.open();
            let (one, two) = tokio::try_join!(read, shared)?;
            assert_eq!(one, two);
            assert_eq!(one, [first]);
        }
        assert_eq!(again.page_reads, 0);
        assert_eq!(b.read.len(), capacity);
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_group_shares_archived_pages_but_sees_the_live_tail_and_new_index() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let mut history = load(&hub).await;
    let figures = Figures {
        evidence_head_pages: 3,
        evidence_page_cache: 1,
        ..page(1)
    };
    let mut expected = Vec::new();
    for _ in 0..4 {
        let m = event(&hub, "evt.forge.pr", 1).await;
        history.take(&m, &figures).await?;
        expected.push(m);
    }
    let published = history.publish();
    let mut reader = published.read();
    let group = || (1..=40).map(|pr| (pr, 101, Issues::new()));
    let selected = reader
        .select_changes(Selection::default(), "demo", group())
        .await;
    assert_eq!(reader.page_reads, 3);
    for pr in 1..=40 {
        let t = Target {
            issue: 101,
            ..target(pr)
        };
        let view = reader
            .selected_view(t, Issues::new(), Some(&selected))
            .await?;
        assert_eq!(
            view.events
                .iter()
                .map(|m| (**m).clone())
                .collect::<Vec<_>>(),
            expected
        );
    }
    assert_eq!(reader.page_reads, 3);
    let selected = reader
        .select_changes(Selection::default(), "demo", group())
        .await;
    assert_eq!(reader.page_reads, 5);
    for i in 5..=7 {
        let m = event(&hub, "evt.forge.pr", 1).await;
        history.take(&m, &figures).await?;
        expected.push(m);
        let mut latest = published.read();
        assert_eq!(selected.root == latest.head.root, i < 7);
        let view = latest
            .selected_view(target(1), Issues::new(), Some(&selected))
            .await?;
        assert_eq!(
            view.events
                .iter()
                .map(|m| (**m).clone())
                .collect::<Vec<_>>(),
            expected
        );
    }
    Ok(())
}

/// An event of the builder that names no number, without its storage time as in an old page.
async fn unnumbered(hub: &MemoryHub) -> Message {
    unnumbered_with(hub, json!({})).await
}

async fn unnumbered_with(hub: &MemoryHub, body: Value) -> Message {
    let builder = hub.connect("builder");
    let about = About {
        repo: Some("demo".into()),
        ..Default::default()
    };
    let draft = Draft::new("evt.builder.built", body).about(about);
    let place = builder.publish(draft).await.unwrap().place;
    let mut m = builder.read_at(&place).await.unwrap().unwrap();
    m.place = Place::new(hub::EVENTS, place.seq);
    m
}

#[tokio::test(start_paused = true)]
async fn what_every_change_needs_is_read_once_also_after_a_new_index_and_a_reload() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let mut history = load(&hub).await;
    let figures = Figures {
        evidence_head_pages: 1,
        evidence_page_cache: 1,
        ..page(1)
    };
    for _ in 0..3 {
        history.take(&unnumbered(&hub).await, &figures).await?;
    }
    let published = history.publish();
    let mut old = published.read();
    for pr in 1..=5 {
        assert_eq!(seen(&mut history, pr).await.0, [1, 2, 3]);
        assert_eq!(history.page_reads, 2);
    }
    history.take(&unnumbered(&hub).await, &figures).await?;
    assert_eq!(seen(&mut history, 1).await.0, [1, 2, 3, 4]);
    assert_eq!(history.page_reads, 3);

    // An older reader can reuse immutable facts, but must only see its
    // own root and must not displace the newer snapshot's cache entry.
    let view = old.selected_view(target(1), Issues::new(), None).await?;
    assert_eq!(view.events.len(), 3);
    assert_eq!(old.page_reads, 0);
    let key = subject(Some("demo"), None);
    assert_eq!(
        Some(&history.shared.lock().unwrap()[&key].root),
        history.head.root.as_ref()
    );

    hub.remove(&Place::new(hub::EVENTS, 1));
    let made = history.made();
    let own = hub.connect("lander");
    let mut view = history.view(target(1), Issues::new()).await?;
    view.restore_visit_times(&own, made).await?;
    history.refresh(&figures).await?;
    // Nothing is asked of EVT again, also not for the place that it no longer has.
    hub.cut("stream:EVT", 0);
    let mut latest = published.read();
    let mut view = latest.selected_view(target(2), Issues::new(), None).await?;
    view.restore_visit_times(&own, made).await?;
    assert_eq!(latest.page_reads, 0);
    let timed = view.events.iter().map(|m| m.accepted_at().is_some());
    assert_eq!(timed.collect::<Vec<_>>(), [false, true, true, true]);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn archived_rows_require_an_object_with_a_valid_envelope_and_body() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let m = event(&hub, "evt.forge.pr", 1).await;
    let saved = row(&m);
    assert_eq!(decode_row(saved.clone())?, m);
    for body in [Value::Null, json!([1, {"key": "value"}]), json!("text")] {
        let mut row = saved.clone();
        row["message"]["body"] = body;
        let live = Message::decode(&serde_json::to_vec(&row["message"])?, m.place.clone())
            .map_err(anyhow::Error::msg)?;
        assert_eq!(decode_row(row)?, live);
    }
    let wire = &saved["message"];
    for value in [
        json!([wire["env"], wire["body"]]),
        json!({"env":wire["env"]}),
        json!({"env":wire["env"],"body":null,"extra":true}),
        {
            let mut invalid = wire.clone();
            invalid["env"]["id"] = json!("");
            invalid
        },
    ] {
        let mut bad = saved.clone();
        bad["message"] = value;
        assert!(decode_row(bad).is_err());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_storage_time_read_before_an_error_is_not_asked_for_again() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let mut history = load(&hub).await;
    let mut first = event(&hub, "evt.forge.pr", 1).await;
    let at = first.accepted_at();
    first.place = Place::new(hub::EVENTS, first.place.seq);
    history.take(&first, &page(BIG)).await?;
    history.take(&unnumbered(&hub).await, &page(BIG)).await?;
    let made = history.made();
    // It sees that EVT is the same one, and the first event alone.
    hub.rights(&json!({"unit": "reader", "identity": "reader", "access": [
        {"access": "r", "target": {"kind": "stream-info", "stream": hub::EVENTS}},
    ]}));
    hub.reads("reader", &["evt.forge.pr".into()]);
    let mut view = history.view(target(1), Issues::new()).await?;
    let refused = view
        .restore_visit_times(&hub.connect("reader"), made)
        .await
        .unwrap_err();
    assert!(!refused.is::<Remade>());
    assert!(hub.refused_reads().iter().any(|(who, _)| who == "reader"));

    // EVT loses the first. Its time is known, and the reload keeps it.
    hub.remove(&first.place);
    history.refresh(&page(BIG)).await?;
    let mut view = history.view(target(1), Issues::new()).await?;
    assert!(view.events.iter().all(|m| m.accepted_at().is_none()));
    view.restore_visit_times(&hub.connect("lander"), made)
        .await?;
    assert_eq!(view.events[0].accepted_at(), at);
    assert!(view.events[1].accepted_at().is_some());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_storage_time_is_of_the_fact_that_was_verified_and_not_of_a_changed_one() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let mut history = load(&hub).await;
    history.take(&unnumbered(&hub).await, &page(BIG)).await?;
    let (own, made) = (hub.connect("lander"), history.made());
    let mut view = history.view(target(1), Issues::new()).await?;
    view.restore_visit_times(&own, made).await?;
    assert!(view.events[0].accepted_at().is_some());

    let name = format!("{PAGES}{}", history.head.pages[0]);
    let change = |page: &mut Value| page["facts"][0]["message"]["body"] = json!({"status": "pass"});
    spoil(&hub, &name, change).await;
    history.refresh(&page(BIG)).await?;
    let mut view = history.view(target(1), Issues::new()).await?;
    assert_eq!(view.events[0].body["status"], "pass");
    view.restore_visit_times(&own, made).await?;
    assert!(view.events[0].accepted_at().is_none());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_lost_page_fails_the_views_that_need_it_and_a_new_index_selects_the_line_once()
-> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let figures = Figures {
        evidence_head_pages: 1,
        evidence_page_cache: 0,
        ..page(1)
    };
    let mut h = load(&hub).await;
    for pr in 1..=4 {
        let m = event(&hub, "evt.forge.pr", pr).await;
        h.take(&m, &figures).await?;
        if pr == 2 {
            let lost = format!("{PAGES}{}", h.head.pages[0]);
            let m = event(&hub, "evt.forge.comment", 9).await;
            h.take(&m, &figures).await?;
            let own = hub.connect("lander");
            let doc = own.doc_get(&lost).await?.unwrap();
            own.doc_delete(&lost, doc.revision).await?;
        }
    }
    let line = || (1..=4).map(|pr| (pr, pr + 100, Issues::new()));
    let mut selected = h.select_changes(Selection::default(), "demo", line()).await;
    let has = |s: &Selection, pr| s.subjects.contains_key(&subject(Some("demo"), Some(pr)));
    // A new index comes before the next group.
    h.take(&event(&hub, "evt.forge.comment", 9).await, &figures)
        .await?;
    let before = h.page_reads;
    for pr in 1..=4 {
        selected = h
            .select_changes(selected, "demo", line().skip(pr as usize - 1).take(1))
            .await;
        assert!((1..=4).all(|pr| has(&selected, pr) == (pr != 2)));
        let view = h
            .selected_view(target(pr), Issues::new(), Some(&selected))
            .await;
        match view {
            Ok(view) => assert!(pr != 2 && view.events.len() == 1),
            Err(e) => assert!(pr == 2 && e.to_string().starts_with("lost evidence page")),
        }
    }
    // Three once, and the lost one for its own group and for its view.
    assert_eq!(h.page_reads - before, 3 + 2);
    Ok(())
}

#[test]
fn the_oldest_shared_facts_past_the_limit_are_not_kept() -> Result<()> {
    let facts: Vec<_> = (1..=4)
        .map(|seq| {
            let mut saved = fixture!("builder/evt.builder.built.v3.examples/ok/compiled-kept");
            saved["env"]["id"] = json!(format!("build-{seq}"));
            fact(&json!({"seq": seq, "message": saved})).map(Arc::new)
        })
        .collect::<Result<_>>()?;
    let size = facts[0].to_json().to_string().len();
    let kept = |most| {
        let (kept, whole) = newest(&facts, most);
        (kept.into_keys().collect::<Vec<_>>(), whole)
    };
    assert_eq!(kept(4 * size), (vec![1, 2, 3, 4], true));
    assert_eq!(kept(4 * size - 1), (vec![2, 3, 4], false));
    assert_eq!(kept(size - 1), (vec![], false));
    Ok(())
}

/// Twelve unnumbered facts exceeding `SHARED_BYTES`: 4 indexed past the shared cache,
/// 7 indexed in the shared cache, and 1 in `recent`.
async fn large_unnumbered_history() -> Result<(MemoryHub, History)> {
    let (hub, _) = MemoryHub::scripted();
    let figures = Figures {
        evidence_head_pages: 1,
        evidence_page_cache: 0,
        ..page(1)
    };
    let mut history = load(&hub).await;
    let text = "x".repeat(SHARED_BYTES / 8);
    for _ in 0..12 {
        let m = unnumbered_with(&hub, json!({"text": text})).await;
        history.take(&m, &figures).await?;
    }
    Ok((hub, history))
}

#[tokio::test(start_paused = true)]
async fn old_facts_past_the_limit_stay_known_to_evt_without_staying_in_memory() -> Result<()> {
    let (hub, mut history) = large_unnumbered_history().await?;
    // EVT has lost every other one.
    for n in (2..=12).step_by(2) {
        hub.remove(&Place::new(hub::EVENTS, n));
    }
    let (own, made) = (hub.connect("lander"), history.made());
    for pr in 1..=2 {
        let mut view = history.view(target(pr), Issues::new()).await?;
        view.restore_visit_times(&own, made).await?;
        let timed = view.events.iter().map(|m| m.accepted_at().is_some());
        assert!(timed.eq((1..=12).map(|n| n % 2 == 1)));
        // The second view asks nothing.
        hub.cut("stream:EVT", 0);
    }
    let shared = &history.shared.lock().unwrap()[&subject(Some("demo"), None)];
    assert!(!shared.whole && shared.facts.len() == 7);
    // What stays for the others is of a fixed size, also where EVT has no event.
    fn fixed<T: Copy>(of: &BTreeMap<u64, T>) -> usize {
        of.len()
    }
    assert_eq!(fixed(&history.stored.known.lock().unwrap()), 12);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn simultaneous_views_share_unchanged_facts_across_recent_indexed_and_tail() -> Result<()> {
    let (hub, mut history) = large_unnumbered_history().await?;
    let published = history.publish();
    let mut reader = published.read();
    let group = (1..=10).map(|pr| (pr, pr + 100, Issues::new()));
    let selected = reader
        .select_changes(Selection::default(), "demo", group)
        .await;
    let mut views = Vec::new();
    for pr in 1..=10 {
        views.push(
            reader
                .selected_view(target(pr), Issues::new(), Some(&selected))
                .await?,
        );
    }
    assert_eq!(views[0].events.len(), 12);
    for view in &views[1..] {
        assert_eq!(view.events.len(), 12);
        for (a, b) in views[0].events.iter().zip(&view.events) {
            assert!(Arc::ptr_eq(a, b));
        }
    }
    // Recent facts are shared directly with the snapshot, and cached unnumbered facts
    // are also shared across views created without a Selection.
    let mut standalone = Vec::new();
    for pr in 1..=3 {
        standalone.push(
            reader
                .selected_view(target(pr), Issues::new(), None)
                .await?,
        );
    }
    let (shared, whole) = {
        let entry = &reader.shared.lock().unwrap()[&subject(Some("demo"), None)];
        (entry.facts.clone(), entry.whole)
    };
    assert!(!whole);
    assert_eq!(reader.recent.len(), 1);
    assert_eq!(shared.len(), 7);
    for view in &standalone {
        assert_eq!(view.events.len(), 12);
        let (mut recent_hits, mut cached_hits, mut beyond_hits) = (0, 0, 0);
        for m in &view.events {
            if let Some((_, recent)) = reader.recent.get(&m.place.seq) {
                assert!(Arc::ptr_eq(m, recent));
                recent_hits += 1;
            } else if let Some(cached) = shared.get(&m.place.seq) {
                assert!(Arc::ptr_eq(m, cached));
                cached_hits += 1;
            } else {
                beyond_hits += 1;
            }
        }
        assert_eq!((recent_hits, cached_hits, beyond_hits), (1, 7, 4));
    }
    // Appending tail news shares both earlier facts and the new tail events.
    let tail_event = Arc::new(unnumbered(&hub).await);
    let tail = [tail_event.clone()];
    let updated: Vec<_> = views
        .iter()
        .map(|v| v.with_news(&tail).expect("unnumbered tail is news"))
        .collect();
    for (before, after) in views.iter().zip(&updated) {
        assert_eq!(after.events.len(), 13);
        for (a, b) in before.events.iter().zip(&after.events) {
            assert!(Arc::ptr_eq(a, b));
        }
        assert!(Arc::ptr_eq(&after.events[12], &tail_event));
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn storage_time_recovery_copies_only_facts_that_gain_a_time_and_stays_independent()
-> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let figures = Figures {
        evidence_head_pages: 1,
        evidence_page_cache: 1,
        ..page(1)
    };
    let mut history = load(&hub).await;
    let builder = hub.connect("builder");
    let forge = hub.connect("forge");
    let about = || About {
        repo: Some("demo".into()),
        ..Default::default()
    };

    // 1. Modern fact that already has a storage time.
    let place = builder
        .publish(Draft::new("evt.builder.built", json!({"n": 1})).about(about()))
        .await?
        .place;
    let timed = builder.read_at(&place).await?.unwrap();
    assert!(timed.accepted_at().is_some());
    history.take(&timed, &figures).await?;

    // 2. Old non-visit fact without a storage time.
    let place = forge
        .publish(Draft::new("evt.forge.comment", json!({"n": 2})).about(about()))
        .await?
        .place;
    let mut comment = forge.read_at(&place).await?.unwrap();
    comment.place = Place::new(hub::EVENTS, place.seq);
    history.take(&comment, &figures).await?;

    // 3. Old visit fact without a storage time that EVT no longer retains.
    let gone = unnumbered_with(&hub, json!({"n": 3})).await;
    history.take(&gone, &figures).await?;
    hub.remove(&gone.place);

    // 4. Old visit fact without a storage time that EVT still retains.
    let live = unnumbered_with(&hub, json!({"n": 4})).await;
    history.take(&live, &figures).await?;

    let (own, made) = (hub.connect("lander"), history.made());
    let mut v1 = history.view(target(1), Issues::new()).await?;
    let mut v2 = history.view(target(2), Issues::new()).await?;
    assert_eq!(v1.events.len(), 4);
    for i in 0..4 {
        assert!(Arc::ptr_eq(&v1.events[i], &v2.events[i]));
    }
    let snapshot_live = v2.events[3].clone();
    assert!(snapshot_live.accepted_at().is_none());

    // Restoring v1 copies only fact 4, leaving facts 1..=3 shared and v2 untouched.
    v1.restore_visit_times(&own, made).await?;
    assert!(v1.events[0].accepted_at().is_some());
    assert!(v1.events[1].accepted_at().is_none());
    assert!(v1.events[2].accepted_at().is_none());
    assert!(v1.events[3].accepted_at().is_some());
    assert!(v2.events[3].accepted_at().is_none());
    assert!(snapshot_live.accepted_at().is_none());
    for i in 0..3 {
        assert!(Arc::ptr_eq(&v1.events[i], &v2.events[i]));
    }
    assert!(!Arc::ptr_eq(&v1.events[3], &v2.events[3]));

    // Restoring v2 uses the cached answer without hitting EVT, copies only fact 4,
    // and keeps the snapshot's copy untouched.
    hub.cut("stream:EVT", 0);
    v2.restore_visit_times(&own, made).await?;
    assert_eq!(v2.events[3].accepted_at(), v1.events[3].accepted_at());
    assert!(snapshot_live.accepted_at().is_none());
    for i in 0..3 {
        assert!(Arc::ptr_eq(&v1.events[i], &v2.events[i]));
    }
    assert!(!Arc::ptr_eq(&v2.events[3], &snapshot_live));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn ready_pulls_finds_active_ready_heads_and_skips_asked_moved_returned_and_closed()
-> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let figures = Figures {
        evidence_head_pages: 1,
        evidence_page_cache: 16,
        ..page(1)
    };
    let mut history = load(&hub).await;
    let forge = hub.connect("forge");
    let sha = |n: u64| format!("{n:040x}");

    let take_pr = |hub: &MemoryHub,
                   forge: &hgl_ai_kit::hub::memory::MemoryClient,
                   pr: u64,
                   issue: u64,
                   head: String,
                   body: Value| {
        let hub = hub.clone();
        let forge = forge.clone();
        async move {
            let about = About {
                repo: Some("demo".into()),
                pr: Some(pr),
                issue: Some(issue),
                head: Some(head),
                ..Default::default()
            };
            let place = forge
                .publish(Draft::new("evt.forge.pr", body).about(about))
                .await?
                .place;
            Ok::<Message, anyhow::Error>(hub.connect("lander").read_at(&place).await?.unwrap())
        }
    };
    let take_ready = |hub: &MemoryHub, pr: Option<u64>, issue: u64, head: String, role: &str| {
        let mut ready = fixture!("roles/evt.roles.ready.v1.examples/ok/v3-no-authors");
        ready["env"]["id"] = json!(format!("ready-{}", hub::new_id()));
        ready["env"]["role"] = json!(role);
        ready["env"]["seat_parts"] = json!({
            "kind": "worker",
            "role": if role == "implementor" { "impl" } else { "review" },
            "repo": "demo",
            "issue": issue,
        });
        let mut about = json!({"repo": "demo", "issue": issue, "head": head});
        if let Some(pr) = pr {
            about["pr"] = json!(pr);
        }
        ready["env"]["about"] = about;
        let place = hub.inject("evt.roles.ready", serde_json::to_vec(&ready).unwrap());
        let own = hub.connect("lander");
        async move { Ok::<Message, anyhow::Error>(own.read_at(&place).await?.unwrap()) }
    };

    let take_threads = |hub: &MemoryHub,
                        forge: &hgl_ai_kit::hub::memory::MemoryClient,
                        pr: u64,
                        issue: u64,
                        head: String| {
        let hub = hub.clone();
        let forge = forge.clone();
        async move {
            let about = About {
                repo: Some("demo".into()),
                pr: Some(pr),
                issue: Some(issue),
                head: Some(head),
                ..Default::default()
            };
            let body = json!({"kind": "review-threads", "blocking": 0});
            let place = forge
                .publish(Draft::new("evt.forge.review", body).about(about))
                .await?
                .place;
            Ok::<Message, anyhow::Error>(hub.connect("lander").read_at(&place).await?.unwrap())
        }
    };

    let opened = || json!({"kind": "pull-request-opened", "files": ["a.rs"], "whole": true});
    let bare_open = || json!({"kind": "pull-request-opened"});
    let read_pr = || fixture!("forge/evt.forge.pr.v1.examples/ok/read")["body"].clone();
    let sync = |push: u64| json!({"kind": "pull-request-synchronized", "push": push, "files": ["a.rs"], "whole": true});

    // PR 1: opened + Ready at H1 -> active.
    let m = take_pr(&hub, &forge, 1, 101, sha(1), opened()).await?;
    history.take(&m, &figures).await?;
    let m = take_ready(&hub, Some(1), 101, sha(1), "implementor").await?;
    history.take(&m, &figures).await?;

    // PR 2: opened, no Ready -> not active.
    let m = take_pr(&hub, &forge, 2, 102, sha(2), opened()).await?;
    history.take(&m, &figures).await?;

    // PR 3: first Ready (pr: None) before PR opened at H3 -> active even after rotation.
    let m = take_ready(&hub, None, 103, sha(3), "implementor").await?;
    history.take(&m, &figures).await?;
    let m = take_pr(&hub, &forge, 3, 103, sha(3), opened()).await?;
    history.take(&m, &figures).await?;

    // PR 4: Ready at H4, pushed to H44 without Ready, then delayed read and bare open
    // at retired H4 -> must stay inactive (never reactivate H4).
    let m = take_pr(&hub, &forge, 4, 104, sha(4), opened()).await?;
    history.take(&m, &figures).await?;
    let m = take_ready(&hub, Some(4), 104, sha(4), "implementor").await?;
    history.take(&m, &figures).await?;
    let m = take_pr(&hub, &forge, 4, 104, sha(44), sync(2)).await?;
    history.take(&m, &figures).await?;
    let m = take_pr(&hub, &forge, 4, 104, sha(4), read_pr()).await?;
    history.take(&m, &figures).await?;
    let m = take_pr(&hub, &forge, 4, 104, sha(4), bare_open()).await?;
    history.take(&m, &figures).await?;

    // PR 5: Ready at H5, pushed to H55, returned to H5 without new Ready -> not active.
    let m = take_pr(&hub, &forge, 5, 105, sha(5), opened()).await?;
    history.take(&m, &figures).await?;
    let m = take_ready(&hub, Some(5), 105, sha(5), "implementor").await?;
    history.take(&m, &figures).await?;
    let m = take_pr(&hub, &forge, 5, 105, sha(55), sync(2)).await?;
    history.take(&m, &figures).await?;
    let m = take_pr(&hub, &forge, 5, 105, sha(5), sync(3)).await?;
    history.take(&m, &figures).await?;

    // PR 6: Ready at H6, closed, then delayed sync and delayed read while still closed -> not active.
    let m = take_pr(&hub, &forge, 6, 106, sha(6), opened()).await?;
    history.take(&m, &figures).await?;
    let m = take_ready(&hub, Some(6), 106, sha(6), "implementor").await?;
    history.take(&m, &figures).await?;
    let m = take_pr(
        &hub,
        &forge,
        6,
        106,
        sha(6),
        json!({"kind": "pull-request-closed"}),
    )
    .await?;
    history.take(&m, &figures).await?;
    let m = take_pr(&hub, &forge, 6, 106, sha(6), sync(2)).await?;
    history.take(&m, &figures).await?;
    let m = take_pr(&hub, &forge, 6, 106, sha(6), read_pr()).await?;
    history.take(&m, &figures).await?;

    // PR 7: Ready naming PR 7 arrives before evt.forge.pr -> inactive until Forge tells of PR 7,
    // then active both before and after page rotation into the index.
    let m = take_ready(&hub, Some(7), 107, sha(7), "implementor").await?;
    history.take(&m, &figures).await?;

    // PR 8: Ready from unauthorized role -> not active.
    let m = take_pr(&hub, &forge, 8, 108, sha(8), opened()).await?;
    history.take(&m, &figures).await?;
    let m = take_ready(&hub, Some(8), 108, sha(8), "reviewer").await?;
    history.take(&m, &figures).await?;

    // PR 9: Ready at H9, then review-threads snapshot observes excursion to H99 -> not active,
    // and remains inactive after returning push to H9 without a fresh Ready.
    let m = take_pr(&hub, &forge, 9, 109, sha(9), opened()).await?;
    history.take(&m, &figures).await?;
    let m = take_ready(&hub, Some(9), 109, sha(9), "implementor").await?;
    history.take(&m, &figures).await?;
    let m = take_threads(&hub, &forge, 9, 109, sha(99)).await?;
    history.take(&m, &figures).await?;

    // PR 10: Ready at H10, then same-SHA higher push (unpublished excursion) -> not active.
    let m = take_pr(&hub, &forge, 10, 110, sha(10), opened()).await?;
    history.take(&m, &figures).await?;
    let m = take_ready(&hub, Some(10), 110, sha(10), "implementor").await?;
    history.take(&m, &figures).await?;
    let m = take_pr(&hub, &forge, 10, 110, sha(10), sync(2)).await?;
    history.take(&m, &figures).await?;

    let mut snap = history.publish().read();
    assert_eq!(
        snap.ready_pulls("demo", &BTreeSet::new()).await?,
        vec![(1, 101, sha(1)), (3, 103, sha(3))]
    );
    // Asked PRs in `skip` are excluded.
    assert_eq!(
        snap.ready_pulls("demo", &BTreeSet::from([1])).await?,
        vec![(3, 103, sha(3))]
    );

    // Once Forge opens PR 7, its earlier (already indexed) Ready activates it,
    // and remains active after further deliveries rotate pages into the index.
    let m = take_pr(&hub, &forge, 7, 107, sha(7), opened()).await?;
    history.take(&m, &figures).await?;
    // Push returning PR 9 to H9 without a fresh Ready must not reactivate PR 9.
    let m = take_pr(&hub, &forge, 9, 109, sha(9), sync(2)).await?;
    history.take(&m, &figures).await?;
    // Fresh Ready on PR 5 and PR 10 activate them, and also rotate PR 7's open page into the index.
    let m = take_ready(&hub, Some(5), 105, sha(5), "implementor").await?;
    history.take(&m, &figures).await?;
    let m = take_ready(&hub, Some(10), 110, sha(10), "implementor").await?;
    history.take(&m, &figures).await?;
    // Extra unrelated event to force the latest pages into the persistent index.
    let m = event(&hub, "evt.forge.comment", 999).await;
    history.take(&m, &figures).await?;

    let mut snap = history.publish().read();
    assert_eq!(
        snap.ready_pulls("demo", &BTreeSet::new()).await?,
        vec![
            (1, 101, sha(1)),
            (3, 103, sha(3)),
            (5, 105, sha(5)),
            (7, 107, sha(7)),
            (10, 110, sha(10)),
        ]
    );
    Ok(())
}
