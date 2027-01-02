//! The risk evidence at a dispatch: asked for once, proven, and held to the
//! last read before the push.
use super::*;
use adaptor::{closes, moves_task, subject};
use hgl_ai_kit::{Clock, Reply, State as Said};
use hgl_ai_lander::settings::seconds;
use service::{
    Fleet, LANDED, REFUSED, RETRY, STATUS, Work as Played, answer_after_the_news, landed, row,
    saved, stated, tries, until,
};

async fn queued(hub: &MemoryHub, r: &Rig) -> Result<(Journal, Peers)> {
    hub.connect("rules")
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let (ask, _, peers) = dispatch_inputs(r, hub).await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    journal.enqueue(&ask, h.clock().now()).await?;
    Ok((journal, peers))
}

async fn unmoved(r: &Rig) -> Result<()> {
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
    Ok(())
}

#[tokio::test]
async fn only_a_proven_and_current_document_starts_an_attempt() -> Result<()> {
    type Reshape = fn(&mut Option<Reply>);
    type Rewrite = fn(&mut Value);
    let same: Reshape = |_| {};
    let keep: Rewrite = |_| {};
    let r = Rig::new().await?;
    let below = |cause| {
        format!("PR tier 2 below minimum 3: add tier-3 to the PR, or clear each cause: {cause}")
    };
    let on_the_pr = below("risk-high on PR #34, until the owner removes it");
    let unread = below(
        "unknown label history of task #12, until the forge reads the history whole with no risk-high that the owner did not remove",
    );
    let cases: [(&str, Reshape, Rewrite); 14] = [
        (
            "the forge refused to refresh the risk: too large",
            |reply| *reply = Some(Reply::refused("too large")),
            keep,
        ),
        (
            "the risk refresh is not of this request",
            |reply| *reply = reply.take().map(Reply::repeated),
            keep,
        ),
        (
            "incomplete reply to a risk refresh",
            |reply| *reply = Some(Reply::done()),
            keep,
        ),
        (
            "the risk evidence is not of this refresh",
            |reply| {
                let value = reply.as_mut().unwrap().value.as_mut().unwrap();
                value["refresh"] = json!("rf-9");
            },
            keep,
        ),
        ("the risk evidence is not of this refresh", same, |doc| {
            doc["read"]["refresh"]["asks"] = json!(["another"])
        }),
        ("risk evidence is older than EVT 1", same, |doc| {
            doc["read"]["refresh"]["through"] = json!(0)
        }),
        ("risk evidence of another stay at the head", same, |doc| {
            doc["read"]["visit"] = json!({"by":"push","push":3})
        }),
        ("closing issues unknown", same, |doc| {
            doc["read"]["complete"] = json!(false);
            doc["read"]["closing"] = json!({"state":"unknown","reason":"cut"});
        }),
        (&on_the_pr, same, |doc| {
            doc["read"]["subjects"][0]["labels"]["names"] = json!(["tier-2", "risk-high"])
        }),
        (&unread, same, |doc| {
            doc["read"]["complete"] = json!(false);
            doc["read"]["subjects"][1]["transitions"] = json!({"state":"unknown","reason":"cut"});
        }),
        ("held by the pull request's label Hold", same, |doc| {
            doc["read"]["subjects"][0]["labels"]["names"] = json!(["tier-2", "Hold"])
        }),
        (
            "held by the pull request's label hold, freeze",
            same,
            |doc| {
                doc["read"]["subjects"][0]["labels"]["names"] = json!(["hold", "tier-2", "freeze"])
            },
        ),
        (
            "events of a closing issue are still to be read",
            same,
            |doc| closes(doc, subject("acme/tools", 7, &[])),
        ),
        (
            "owner-question label on PR, task or closing issue",
            same,
            |doc| {
                doc["read"]["subjects"][1]["labels"]["names"] =
                    json!(["risk:ordinary", "needs-owner"])
            },
        ),
    ];
    for (why, reply, result) in cases {
        let (hub, _) = MemoryHub::scripted();
        let (mut journal, peers) = queued(&hub, &r).await?;
        peers.adaptor.on_reply(reply);
        peers.adaptor.on_result(result);
        let sent = journal
            .attempt(
                &r.remote,
                r.staged.clone(),
                r.mark.clone(),
                &peers.gate(),
                async || Ok(9),
            )
            .await;
        assert_eq!(sent.unwrap_err().to_string(), why);
        assert!(journal.record().is_none(), "{why}");
        assert_eq!(peers.adaptor.asked(), 1, "{why}");
        unmoved(&r).await?;
    }
    Ok(())
}

/// The refresh names an issue that the receiver was not asked about, or one
/// more that would be closed, also one that the question did name.
#[tokio::test]
async fn an_issue_not_asked_about_or_not_the_task_starts_no_attempt() -> Result<()> {
    let r = Rig::new().await?;
    let known = [("demo".to_owned(), 77)].into();
    let closing = "the title, the description or a comment would close #77, which is not the task";
    for (closed, issues, why) in [
        (
            false,
            vec![],
            Some("the forge's receiver was not asked about issue #12"),
        ),
        (true, vec![12], Some(closing)),
        (true, vec![12, 77], Some(closing)),
        // Last, since it moves `main`.
        (false, vec![12], None),
    ] {
        let (hub, _) = MemoryHub::scripted();
        let (mut journal, mut peers) = queued(&hub, &r).await?;
        peers.asked.issues = issues;
        if closed {
            let adaptor = &peers.adaptor;
            adaptor.on_result(|doc| closes(doc, subject("acme/demo", 77, &[])));
        }
        let mut gate = peers.gate();
        gate.issues = &known;
        let position = async || Ok(9);
        let sent = journal
            .attempt(&r.remote, r.staged.clone(), r.mark.clone(), &gate, position)
            .await;
        let Some(why) = why else {
            sent?;
            continue;
        };
        assert_eq!(sent.unwrap_err().to_string(), why);
        assert!(journal.record().is_none());
        unmoved(&r).await?;
    }
    Ok(())
}

/// The hub does not say when the stream of a bound place was made.
#[tokio::test]
async fn a_bound_place_without_an_answer_starts_no_attempt() -> Result<()> {
    let r = Rig::new().await?;
    for stream in ["EVT", "KV_doc_rules", "KV_doc_owner", "KV_doc_forge"] {
        let (hub, _) = MemoryHub::scripted();
        let (mut journal, peers) = queued(&hub, &r).await?;
        hub.cut(&format!("stream:{stream}"), 0);
        let gate = peers.gate();
        let position = async || Ok(9);
        let sent = journal
            .attempt(&r.remote, r.staged.clone(), r.mark.clone(), &gate, position)
            .await;
        assert!(sent.is_err(), "{stream}");
        assert!(journal.record().is_none(), "{stream}");
        unmoved(&r).await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_question_on_either_name_of_a_moved_task_holds() -> Result<()> {
    let r = Rig::new().await?;
    let moved = [("demo".to_owned(), 12), ("tools".to_owned(), 5)].into();
    for (issue, held) in [("demo#12", true), ("tools#5", true), ("demo#18", false)] {
        let (hub, _) = MemoryHub::scripted();
        let (mut journal, peers) = queued(&hub, &r).await?;
        peers.adaptor.on_result(|doc| {
            moves_task(doc, subject("acme/tools", 5, &["risk:ordinary"]));
        });
        let id = "q-0123abcd";
        let question = json!({"id":id,"kind":"question","title":"choice","state":"open",
            "issue":issue,"seat":"seat-a","created_at":"20261127T100000Z",
            "updated_at":"20261127T100000Z","seq":1});
        let owner = hub.connect("owner");
        owner
            .doc_create(&format!("doc.owner.thread.{id}"), question)
            .await?;
        let mut gate = peers.gate();
        gate.issues = &moved;
        let position = async || Ok(9);
        let sent = journal
            .attempt(&r.remote, r.staged.clone(), r.mark.clone(), &gate, position)
            .await;
        if held {
            let why = sent.unwrap_err().to_string();
            assert_eq!(why, "open owner question on PR, task or closing issue");
            unmoved(&r).await?;
        } else {
            // Last, since it moves `main`.
            sent?;
        }
    }
    Ok(())
}

/// `through` is the tail when the forge was read. Other work published since
/// the lander's own read puts it past that, and the attempt goes on.
#[tokio::test]
async fn evidence_read_after_events_of_other_work_still_lands() -> Result<()> {
    let r = Rig::new().await?;
    let (hub, _) = MemoryHub::scripted();
    let (mut journal, peers) = queued(&hub, &r).await?;
    peers
        .adaptor
        .on_result(|doc| doc["read"]["refresh"]["through"] = json!(50));
    let gate = peers.gate();
    let position = async || Ok(9);
    journal
        .attempt(&r.remote, r.staged.clone(), r.mark.clone(), &gate, position)
        .await?;
    let landed = journal.record().unwrap().staged.merge.clone();
    assert_eq!(r.primary.resolve_commit(MAIN).await?, landed);
    Ok(())
}

/// The adaptor writes again after the attempt is saved, with the same labels
/// and no event: once during the second check, once during the last tail read.
#[tokio::test]
async fn a_document_written_again_before_the_push_blocks_it() -> Result<()> {
    for at in [2, 3] {
        let r = Rig::new().await?;
        let (hub, _) = MemoryHub::scripted();
        let (mut journal, peers) = queued(&hub, &r).await?;
        let calls = std::sync::atomic::AtomicU32::new(0);
        let position = async || {
            if calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1 == at {
                peers.adaptor.refresh(34, &r.staged.head, None).await?;
            }
            Ok(9)
        };
        let sent = journal
            .attempt(
                &r.remote,
                r.staged.clone(),
                r.mark.clone(),
                &peers.gate(),
                position,
            )
            .await;
        let why = sent.unwrap_err().to_string();
        assert!(why.contains("risk evidence changed during gate"), "{why}");
        assert!(journal.record().is_some());
        unmoved(&r).await?;
    }
    Ok(())
}

/// The adaptor states an edit at the same head while the lander is at its
/// last read of the hub, and has not written the document again yet.
#[tokio::test]
async fn an_edit_delivered_during_the_last_read_stops_the_push() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Played::Pass).await?;
    let facts = fleet.facts().await?;
    fleet.publish(&facts).await?;
    let read = facts.iter().find(|m| m.body["kind"] == "pull-request-read");
    let mut edited = read.unwrap().clone();
    edited.env.id = "edited".into();
    edited.body = json!({"kind":"pull-request-edited","revision":{
        "updated_at":"2026-12-22T09:00:00Z","fingerprint":"b".repeat(64)}});
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let document = format!("get:{}", adaptor::key(34));
    let act = async {
        hub.until(saved).await;
        // Both checks held once it says ready. Of the two reads of the
        // document that follow, the last tail read is before the second.
        let mut last = 0;
        loop {
            let read = hub.gate(&document);
            read.reached().await;
            last += readies(&hub);
            if last == 2 {
                let forge = fleet.hub("forge");
                let place = forge.publish(jetstream::draft(&edited)).await?.place.seq;
                let taken = |w: &Value| w["through"].as_u64() >= Some(place);
                let evidence = "doc.lander.evidence";
                hub.until(|hub| {
                    let mut writes = hub.writes().into_iter();
                    writes.any(|w| w.name == evidence && taken(&w.value))
                })
                .await;
                read.open();
                break;
            }
            read.open();
        }
        let over = |hub: &MemoryHub| {
            let missed = |w: &Value| w["attempt"]["state"] == "Missed";
            hub.writes().iter().any(|w| missed(&w.value)) || !stated(hub, LANDED).is_empty()
        };
        hub.until(over).await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    // The lander stopped it, not the receiver.
    assert!(attempts(&fleet.rig.primary).is_empty());
    assert!(stated(&hub, LANDED).is_empty());
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    running.stop().await?;
    Ok(())
}

/// The adaptor writes the document again while the attempt is saved: the
/// second check refuses the proof, and no status has said ready. The next
/// attempt has its own proof and lands.
#[tokio::test]
async fn an_ask_is_not_called_ready_when_its_document_changes_at_the_save() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Played::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let state = |hub: &MemoryHub, is: &str| {
        let mut writes = hub.writes().into_iter();
        writes.any(|w| w.name == KEY && w.value["attempt"]["state"] == is)
    };
    let act = async {
        // The first write after the save is held: the second check follows.
        loop {
            let write = hub.gate(&format!("put:{KEY}"));
            write.reached().await;
            if saved(&hub) {
                let head = &fleet.rig.staged.head;
                fleet.adaptor.refresh(34, head, None).await?;
                write.open();
                break;
            }
            write.open();
        }
        hub.until(|hub| state(hub, "Missed") || landed(hub)).await;
        assert!(!landed(&hub));
        assert_eq!((readies(&hub), fleet.adaptor.asked()), (0, 1));
        assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
        wake(&fleet, "read-again").await?;
        hub.until(landed).await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert_eq!((readies(&hub), fleet.adaptor.asked()), (1, 2));
    running.stop().await?;
    Ok(())
}

/// A finding is stated after both checks held, and is not delivered here: the
/// last read of the tail finds it. The missed attempt is not called ready.
#[tokio::test]
async fn an_event_at_the_tail_stops_the_push_and_takes_ready_back() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Played::Pass).await?;
    let facts = fleet.facts().await?;
    fleet.publish(&facts).await?;
    let mut late = facts.last().unwrap().clone();
    assert_eq!(late.env.kind, "evt.forge.review");
    late.env.id = "late".into();
    late.body["blocking"] = json!(1);
    late.body["unresolved"] = json!(1);
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let document = format!("get:{}", adaptor::key(34));
    let act = async {
        loop {
            let read = hub.gate(&document);
            read.reached().await;
            if readies(&hub) == 1 {
                running.stop().await?;
                // Without a new document, so that only the tail shows it.
                let forge = fleet.hub("forge");
                forge.publish(jetstream::draft(&late)).await?;
                read.open();
                break;
            }
            read.open();
        }
        let over = |hub: &MemoryHub| {
            let last = stated(hub, STATUS).pop();
            landed(hub) || last.is_some_and(|m| m.body["outcome"] != "ready")
        };
        hub.until(over).await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert!(stated(&hub, LANDED).is_empty());
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    Ok(())
}

/// An event delivered while the mark commit is written, after every read.
#[tokio::test]
async fn news_delivered_while_the_mark_is_written_stops_the_push() -> Result<()> {
    let r = Rig::new().await?;
    let (hub, _) = MemoryHub::scripted();
    let (mut journal, peers) = queued(&hub, &r).await?;
    // Whether the workspace holds the mark commit of a landing.
    let written = || {
        let all = ["cat-file", "--batch-all-objects", "--batch"];
        let mut git = std::process::Command::new("git");
        // As the workspace runs it: no configuration of the host counts.
        git.env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null");
        let git = git.arg("--git-dir").arg(r.remote.ws.path()).args(all);
        let objects = git.output().unwrap();
        let why = String::from_utf8_lossy(&objects.stderr);
        assert!(objects.status.success(), "{why}");
        String::from_utf8_lossy(&objects.stdout).contains("\"land\":{")
    };
    assert!(!written());
    let mut gate = peers.gate();
    gate.news = &written;
    let position = async || Ok(9);
    let sent = journal
        .attempt(&r.remote, r.staged.clone(), r.mark.clone(), &gate, position)
        .await;
    let why = sent.unwrap_err().to_string();
    assert_eq!(why, "news of the change during the last checks");
    assert!(attempts(&r.primary).is_empty());
    unmoved(&r).await?;
    // Nothing was pushed, so it does not count as an attempt.
    journal.recover(&r.remote).await?;
    assert!(journal.counted().is_empty());
    Ok(())
}

/// The read asked for by the attempt finds a risk-high that no event showed.
#[tokio::test]
async fn an_ask_is_not_called_ready_before_its_own_read_is_judged() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Played::Pass).await?;
    fleet.adaptor.on_result(|doc| {
        if doc["read"]["refresh"]["asks"].is_array() {
            doc["read"]["subjects"][0]["labels"]["names"] = json!(["tier-2", "risk-high"]);
        }
    });
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let act = async {
        hub.until(|_| fleet.adaptor.asked() == 1).await;
        assert_eq!(readies(&hub), 0);
        wake(&fleet, "read-again").await?;
        hub.until(|hub| line_one(hub, "below minimum 3")).await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert_eq!(fleet.adaptor.asked(), 1);
    assert_eq!(readies(&hub), 0);
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    running.stop().await?;
    Ok(())
}

/// hgl-ai#7707: the task was `risk:sensitive` once. The status has the minimum until the
/// pull request's label meets it.
#[tokio::test]
async fn a_status_has_the_minimum_tier_until_the_label_meets_it() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Played::Pass).await?;
    fleet.adaptor.on_result(|doc| {
        doc["read"]["subjects"][1]["transitions"]["latest"] = json!([{
            "label":"risk:sensitive","action":"removed","id":9,
            "at":"2026-12-21T12:00:00Z","actor":{"id":8,"login":"who","owner":true}}]);
    });
    let facts = fleet.facts().await?;
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let low = |m: &Message| row(m, 1).1.contains("PR tier 2 below minimum 3");
    until(&lander, &hub, |hub| stated(hub, STATUS).iter().any(low)).await;
    for m in stated(&hub, STATUS).iter().filter(|m| low(m)) {
        assert_eq!(m.body["minimum_tier"], 3);
        assert_eq!(m.body["outcome"], "not_ready");
    }
    assert!(!landed(&hub));
    // It lands, so the tier of the new label was judged and holds.
    let raised = pull_labelled(&facts, "label-raised", &["tier-3"]);
    fleet.publish(&[raised]).await?;
    until(&lander, &hub, landed).await;
    let last = stated(&hub, STATUS).pop().unwrap();
    assert!(last.body.get("minimum_tier").is_none());
    running.stop().await?;
    Ok(())
}

/// Only a train needs the review, so its lack already has line 9 when the tier
/// is judged. The alarm names the tier all the same.
#[tokio::test]
async fn a_low_tier_behind_a_missing_review_to_join_still_warns() -> Result<()> {
    // A third of the lease. Only the landing loop waits this long, so each
    // such wait ends a look at the queue.
    const LOOK: u32 = 29;
    let (fleet, hub, idle) = Fleet::watched_for(Played::Silent, LOOK).await?;
    let file = fleet.dir.path().join("host.toml");
    let text = std::fs::read_to_string(&file)?;
    std::fs::write(file, text.replace("[lander]", "[lander]\nwrite_v5=true"))?;
    fleet.figures(&format!(
        "retry_seconds={RETRY}\nlease_seconds={}\nnot_ready_seconds={LOOK}",
        3 * LOOK
    ))?;
    let rules = fleet.hub("rules");
    let key = "doc.rules.rules";
    let mut doc = rules.doc_get(key).await?.unwrap();
    doc.value["flow"] = json!([{"id":"join","steps":{
        "join":{"needs":["reviewed"]}, "land":{"needs":["tested"]}}}]);
    rules.doc_update(key, doc.value, doc.revision).await?;
    fleet.adaptor.on_result(|doc| {
        doc["read"]["subjects"][0]["labels"]["names"] = json!(["tier-1"]);
    });
    let mut facts = fleet.facts().await?;
    facts.retain(|m| m.env.kind != "evt.roles.receipt");
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let act = async {
        hub.until(|hub| !stated(hub, STATUS).is_empty()).await;
        // The first word can be of a wait from before the ask.
        for _ in 0..2 {
            idle.notified().await;
            fleet.clock.advance(seconds(LOOK));
        }
        idle.notified().await;
    };
    tokio::select! {
        biased;
        () = act => {}
        ended = lander.work() => panic!("{ended:?}"),
    }
    let last = stated(&hub, STATUS).pop().unwrap();
    let (_, why) = row(&last, 9);
    assert!(why.starts_with("cannot join: missing"), "{last:?}");
    let shown = service::health(&fleet).await?;
    assert!(
        shown.contains("cannot join: PR tier 1 below minimum 2"),
        "{shown}"
    );
    running.stop().await?;
    Ok(())
}

fn readies(hub: &MemoryHub) -> usize {
    let all = stated(hub, STATUS);
    all.iter().filter(|m| m.body["outcome"] == "ready").count()
}

pub(crate) fn labelled(id: &str, repo: &str, number: u64, names: &[&str]) -> Message {
    let bytes =
        include_bytes!("../../../../contracts/forge/evt.forge.issue.v1.examples/ok/labelled.json");
    let mut m = Message::decode(bytes, Place::new("EVT", 1)).unwrap();
    m.env.id = id.into();
    let about = m.env.about.as_mut().unwrap();
    (about.repo, about.issue) = (Some(repo.into()), None);
    m.body["number"] = json!(number);
    m.body["names"] = json!(names);
    m.body["labels"] = json!((1..=names.len()).collect::<Vec<_>>());
    m
}

fn line_one(hub: &MemoryHub, said: &str) -> bool {
    stated(hub, STATUS)
        .iter()
        .any(|m| row(m, 1).1.contains(said))
}

/// A read at the same head wakes the loop of `demo`, which an event of
/// another repository does not, and leaves the document current.
async fn wake(fleet: &Fleet, id: &str) -> Result<()> {
    let facts = fleet.facts().await?;
    let read = facts.iter().find(|m| m.body["kind"] == "pull-request-read");
    let mut read = read.unwrap().clone();
    read.env.id = id.into();
    fleet.hub("forge").publish(jetstream::draft(&read)).await?;
    Ok(())
}

/// The task, which has moved to another repository, turns risk-high there
/// after the attempt is saved. Nothing lands until the owner has cleared it.
#[tokio::test]
async fn a_moved_task_raised_after_the_save_holds_the_landing_until_the_owner_clears_it()
-> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Played::Pass).await?;
    let names = Arc::new(std::sync::Mutex::new((vec!["risk:ordinary"], json!([]))));
    let now = names.clone();
    fleet.adaptor.on_result(move |doc| {
        let (labels, latest) = now.lock().unwrap().clone();
        let mut issue = subject("acme/tools", 7, &labels);
        issue["transitions"]["latest"] = latest;
        moves_task(doc, issue);
    });
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let head = fleet.rig.staged.head.clone();
    let act = async {
        hub.until(saved).await;
        *names.lock().unwrap() = (vec!["risk:ordinary", "risk-high"], json!([]));
        let raised = labelled("raised", "tools", 7, &["risk-high"]);
        // The event alone stops it: the document still stands as it was.
        fleet.publish(&[raised]).await?;
        let over = |hub: &MemoryHub| {
            let missed = |w: &Value| w["attempt"]["state"] == "Missed";
            hub.writes().iter().any(|w| missed(&w.value)) || !stated(hub, LANDED).is_empty()
        };
        hub.until(over).await;
        assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
        fleet.adaptor.refresh(34, &head, None).await?;
        wake(&fleet, "read-1").await?;
        hub.until(|hub| line_one(hub, "below minimum 3")).await;
        assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
        let owner = json!({"id":8,"login":"Owner","owner":true});
        let removed = json!([{"label":"risk-high","action":"removed","id":9,
            "at":"2026-12-22T09:00:00Z","actor":owner}]);
        *names.lock().unwrap() = (vec!["risk:ordinary"], removed);
        fleet
            .publish(&[labelled("cleared", "tools", 7, &[])])
            .await?;
        fleet.adaptor.refresh(34, &head, None).await?;
        wake(&fleet, "read-2").await?;
        hub.until(|hub| !stated(hub, LANDED).is_empty()).await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    assert_eq!(stated(&hub, LANDED).len(), 1);
    assert!(stated(&hub, REFUSED).is_empty());
    running.stop().await?;
    Ok(())
}

const NOT_JUDGED: (&str, &str) = ("missing", "not judged: an earlier prerequisite is unmet");

/// No event ever showed the task's labels, as for a task labelled before the
/// hub existed. This one review is enough for a standard task only.
#[tokio::test]
async fn a_task_without_a_label_event_is_reviewed_by_the_documents_labels() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Played::Pass).await?;
    let names = Arc::new(std::sync::Mutex::new(vec!["risk:ordinary"]));
    let now = names.clone();
    fleet.adaptor.on_result(move |doc| {
        doc["read"]["subjects"][1]["labels"]["names"] = json!(*now.lock().unwrap());
    });
    let mut facts = fleet.facts().await?;
    facts.retain(|m| m.env.kind != "evt.forge.issue");
    for m in facts
        .iter_mut()
        .filter(|m| m.env.kind == "evt.roles.receipt")
    {
        m.env.model = Some("gpt-6-sol".into());
        m.body["model"] = json!("gpt-6-sol");
        m.body["family"] = json!("another");
    }
    fleet.publish(&facts).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let second = |hub: &MemoryHub| {
        let last = stated(hub, STATUS).pop();
        last.is_some_and(|m| row(&m, 2).1.contains("final"))
    };
    let either = |hub: &MemoryHub| second(hub) || !stated(hub, LANDED).is_empty();
    until(&lander, &hub, either).await;
    assert!(second(&hub) && stated(&hub, LANDED).is_empty());
    assert_eq!(fleet.adaptor.asked(), 0);
    *names.lock().unwrap() = vec!["risk:ordinary", "complexity:standard"];
    let head = &fleet.rig.staged.head;
    fleet.adaptor.refresh(34, head, None).await?;
    wake(&fleet, "read-again").await?;
    until(&lander, &hub, |hub| !stated(hub, LANDED).is_empty()).await;
    assert!(stated(&hub, REFUSED).is_empty());
    running.stop().await?;
    Ok(())
}

#[tokio::test]
async fn a_finding_without_a_document_is_shown_and_ends_the_ask_once_there_is_one() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Played::Pass).await?;
    let mut facts = fleet.facts().await?;
    for m in &mut facts {
        if m.env.kind == "evt.roles.receipt" {
            m.body["verdict"] = json!("findings");
        }
        fleet
            .hub(&m.env.sender)
            .publish(jetstream::draft(m))
            .await?;
    }
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, |hub| line_one(hub, "no risk evidence")).await;
    let last = stated(&hub, STATUS).pop().unwrap();
    assert_eq!(row(&last, 2), NOT_JUDGED);
    let (status, why) = row(&last, 4);
    assert_eq!(status, "missing");
    assert!(why.starts_with("review findings at EVT "), "{why}");
    assert!(stated(&hub, REFUSED).is_empty());
    let head = &fleet.rig.staged.head;
    fleet.adaptor.refresh(34, head, None).await?;
    wake(&fleet, "read-again").await?;
    until(&lander, &hub, |hub| !stated(hub, REFUSED).is_empty()).await;
    assert_eq!(stated(&hub, REFUSED)[0].body["failure"], "findings");
    running.stop().await?;
    Ok(())
}

fn service_seconds(n: u32) -> chrono::Duration {
    hgl_ai_lander::settings::seconds(n)
}

#[tokio::test]
async fn without_a_document_the_ask_waits_and_says_so() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Played::Pass).await?;
    let facts = fleet.facts().await?;
    for m in &facts {
        let event = jetstream::draft(m);
        fleet.hub(&m.env.sender).publish(event).await?;
    }
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, |hub| line_one(hub, "no risk evidence")).await;
    // The rules here accept this review for a class that is `unknown`.
    let last = stated(&hub, STATUS).pop().unwrap();
    assert_eq!(row(&last, 2), NOT_JUDGED);
    let unread = "the labels of the pull request are unknown";
    assert_eq!(row(&last, 7), ("missing", unread));
    assert_eq!(fleet.adaptor.asked(), 0);
    let head = &fleet.rig.staged.head;
    fleet.adaptor.refresh(34, head, None).await?;
    wake(&fleet, "read-again").await?;
    until(&lander, &hub, |hub| !stated(hub, LANDED).is_empty()).await;
    assert_eq!(fleet.adaptor.asked(), 1);
    assert!(stated(&hub, REFUSED).is_empty());
    running.stop().await?;
    Ok(())
}

/// The forge does not answer within the figure in force, then refuses, then answers. Each try
/// asks under a new id after the whole retry delay, and no status says ready before the proof.
#[tokio::test]
async fn a_silent_forge_is_waited_for_by_the_setting_and_asked_afresh() -> Result<()> {
    const SILENT: u32 = 7;
    let (fleet, hub, idle) = Fleet::watched(Played::EventsFirst).await?;
    fleet.figures(&format!("retry_seconds={RETRY}\nrisk_seconds={SILENT}"))?;
    let mut nth = 0;
    fleet.adaptor.on_reply(move |reply| {
        nth += 1;
        match nth {
            1 => *reply = None,
            2 => *reply = Some(Reply::refused("too large")),
            _ => {}
        }
    });
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    let reply = fleet.ask("coordinator", fleet.landing()).await?;
    assert_eq!(reply.state, Said::Accepted);
    let began = fleet.clock.now();
    let act = async {
        answer_after_the_news(&hub).await;
        // Any end of a look ends each wait: a rest of any length, one request more, or an
        // outcome. What it was is asserted after that, so a wrong one fails at once.
        let out =
            |hub: &MemoryHub| !stated(hub, LANDED).is_empty() || !stated(hub, REFUSED).is_empty();
        let asked = async |n: usize, last: u64| {
            let over = |hub: &MemoryHub| tries(hub).len() >= n || saved(hub) || out(hub);
            tokio::select! {
                biased;
                () = hub.until(over) => {}
                rest = idle.round_after(last) => panic!("no try {n}: {rest:?}"),
            }
            let tries = tries(&hub);
            assert_eq!(tries.len(), n);
            let asked = &tries[n - 1];
            assert_eq!(asked.until, Some(asked.at + service_seconds(SILENT)));
        };
        let mut last = 0;
        asked(1, last).await;
        fleet.clock.advance(service_seconds(SILENT));
        for (n, why) in [
            (1, "the forge did not refresh the risk in time"),
            (2, "the forge refused to refresh the risk: too large"),
        ] {
            let over = |hub: &MemoryHub| tries(hub).len() > n || saved(hub) || out(hub);
            let rest = tokio::select! {
                biased;
                () = hub.until(over) => None,
                rest = idle.round_after(last) => Some(rest),
            };
            let tries = tries(&hub);
            assert_eq!(tries.len(), n, "asked again before the delay");
            let said: Vec<_> = tries[n - 1].said.iter().map(|m| row(m, 1)).collect();
            assert_eq!(said, [("missing", why)], "try {n}");
            assert!(!saved(&hub) && !out(&hub));
            assert_eq!(readies(&hub), 0);
            assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
            let rest = rest.expect("a rest after the attempt");
            assert_eq!(rest.end, fleet.clock.now() + service_seconds(RETRY));
            last = rest.id;
            fleet.clock.set(rest.end);
            asked(n + 1, last).await;
        }
        tokio::select! {
            biased;
            () = hub.until(|hub| tries(hub).len() > 3 || out(hub)) => {}
            _ = idle.round_after(last) => {}
        }
        let tries = tries(&hub);
        assert_eq!(tries.len(), 3);
        let third = tries[2].said.first().expect("a decision of the third try");
        assert_eq!(third.body["outcome"], "ready", "{:?}", row(third, 1));
        assert_eq!(stated(&hub, LANDED).len(), 1);
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    let tries = tries(&hub);
    let after: Vec<_> = tries.iter().map(|t| (t.at - began).num_seconds()).collect();
    let (silent, retry) = (i64::from(SILENT), i64::from(RETRY));
    assert_eq!(after, [0, silent + retry, silent + 2 * retry]);
    let ids: std::collections::BTreeSet<_> = tries.iter().map(|t| &t.id).collect();
    assert_eq!(ids.len(), 3);
    let asks = stated(&hub, "req.forge.refresh-risk");
    assert!(asks.iter().all(|m| m.env.sender == "lander"));
    running.stop().await?;
    Ok(())
}

/// Stopped after the save and before the push: the next lander settles the
/// attempt and asks again before its own.
#[tokio::test]
async fn a_restart_before_the_push_asks_again() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Played::Pass).await?;
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    until(&lander, &hub, saved).await;
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    running.stop().await?;
    drop(lander);
    fleet.clock.advance(service_seconds(600));
    let (lander, running) = fleet.start(fleet.site()).await?;
    until(&lander, &hub, |hub| !stated(hub, LANDED).is_empty()).await;
    let asks = fleet.adaptor.asks.lock().unwrap().clone();
    assert_eq!(asks.len(), 2);
    assert_ne!(asks[0].env.id, asks[1].env.id);
    assert_eq!(asks[0].body["visit"], json!({"by":"opened"}));
    running.stop().await?;
    Ok(())
}

/// However long the setting, a silent forge is not waited for past the lease.
#[tokio::test]
async fn the_wait_for_the_forge_ends_with_the_lease() -> Result<()> {
    let r = Rig::new().await?;
    let (hub, clock) = MemoryHub::scripted();
    let (mut journal, peers) = queued(&hub, &r).await?;
    peers.adaptor.on_reply(|reply| *reply = None);
    let mut gate = peers.gate();
    gate.risk_wait = TTL * 100;
    let position = async || Ok(9);
    let sent = journal.attempt(&r.remote, r.staged.clone(), r.mark.clone(), &gate, position);
    let expire = async {
        hub.until(|hub| !stated(hub, "req.forge.refresh-risk").is_empty())
            .await;
        clock.advance(TTL);
        std::future::pending::<()>().await
    };
    let why = tokio::select! {
        sent = sent => sent.unwrap_err().to_string(),
        () = expire => unreachable!(),
    };
    assert_eq!(why, "the forge did not refresh the risk in time");
    assert!(journal.record().is_none());
    unmoved(&r).await
}

/// The forge's event for these labels of the pull request.
pub(crate) fn pull_labelled(facts: &[Message], id: &str, names: &[&str]) -> Message {
    let of = |m: &&Message| m.body["kind"] == "pull-request-labelled";
    let mut m = facts.iter().find(of).unwrap().clone();
    m.env.id = id.into();
    m.body["names"] = json!(names);
    m.body["labels"] = json!((1..=names.len()).collect::<Vec<_>>());
    m
}

/// Line 7 of the last status.
fn held_by(hub: &MemoryHub, label: &str) -> bool {
    let why = format!("held by the pull request's label {label}");
    let last = stated(hub, STATUS).pop();
    last.is_some_and(|m| row(&m, 7) == ("fails", &why))
}

/// No setting of the owner's questions lets it through, and other names can
/// be set. No gate is asked for while it is held.
#[tokio::test]
async fn a_label_put_on_before_the_ask_holds_the_landing_until_it_is_taken_off() -> Result<()> {
    for (label, setting) in [
        ("hold", None),
        ("Freeze", None),
        ("wait", Some("hold_labels=['wait']")),
    ] {
        let (fleet, hub) = Fleet::on_memory(Played::Pass).await?;
        let landing = fleet.dir.path().join("landing.toml");
        let text = std::fs::read_to_string(&landing)?;
        let text = text.replace("tier3_paths=[]", "tier3_paths=[]\nowner_question_labels=[]");
        std::fs::write(&landing, text)?;
        if let Some(setting) = setting {
            let host = fleet.dir.path().join("host.toml");
            let text = std::fs::read_to_string(&host)?;
            std::fs::write(&host, format!("{text}{setting}\n"))?;
        }
        let facts = fleet.facts().await?;
        fleet.publish(&facts).await?;
        let on = pull_labelled(&facts, "label-on", &["tier-2", label]);
        fleet.publish(&[on]).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        let reply = fleet.ask("coordinator", fleet.landing()).await?;
        assert_eq!(reply.state, Said::Accepted);
        let either = |hub: &MemoryHub| held_by(hub, label) || landed(hub);
        until(&lander, &hub, either).await;
        assert!(held_by(&hub, label) && !landed(&hub), "{label}");
        assert_eq!(fleet.adaptor.asked(), 0);
        assert!(!saved(&hub) && stated(&hub, "req.builder.run").is_empty());
        assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
        let off = pull_labelled(&facts, "label-off", &["tier-2"]);
        fleet.publish(&[off]).await?;
        until(&lander, &hub, landed).await;
        assert!(stated(&hub, REFUSED).is_empty());
        running.stop().await?;
    }
    Ok(())
}

/// The label is put on once the attempt is saved. The event alone stops the
/// push, and so does the document alone, for a webhook that is late.
#[tokio::test]
async fn a_label_put_on_between_the_ask_and_the_push_stops_it() -> Result<()> {
    for by_event in [true, false] {
        let (fleet, hub) = Fleet::on_memory(Played::Pass).await?;
        let facts = fleet.facts().await?;
        fleet.publish(&facts).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        let head = fleet.rig.staged.head.clone();
        let on = pull_labelled(&facts, "label-on", &["tier-2", "hold"]);
        let act = async {
            // The write after the save is held: the second check follows.
            loop {
                let write = hub.gate(&format!("put:{KEY}"));
                write.reached().await;
                if saved(&hub) {
                    if by_event {
                        let forge = fleet.hub("forge");
                        forge.publish(jetstream::draft(&on)).await?;
                    } else {
                        fleet.adaptor.on_result(|doc| {
                            let names = &mut doc["read"]["subjects"][0]["labels"]["names"];
                            *names = json!(["tier-2", "hold"]);
                        });
                        fleet.adaptor.refresh(34, &head, None).await?;
                    }
                    write.open();
                    break;
                }
                write.open();
            }
            let missed = |hub: &MemoryHub| {
                let mut writes = hub.writes().into_iter();
                writes.any(|w| w.name == KEY && w.value["attempt"]["state"] == "Missed")
            };
            hub.until(|hub| missed(hub) || landed(hub)).await;
            assert!(!landed(&hub), "{by_event}");
            fleet.adaptor.refresh(34, &head, None).await?;
            wake(&fleet, "read-held").await?;
            hub.until(|hub| held_by(hub, "hold") || landed(hub)).await;
            assert!(!landed(&hub), "{by_event}");
            assert!(attempts(&fleet.rig.primary).is_empty());
            assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
            assert_eq!((readies(&hub), fleet.adaptor.asked()), (0, 1));
            fleet.adaptor.on_result(|_| {});
            let off = pull_labelled(&facts, "label-off", &["tier-2"]);
            fleet.publish(&[off]).await?;
            hub.until(landed).await;
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            biased;
            done = act => done?,
            ended = lander.work() => panic!("{ended:?}"),
        }
        assert!(stated(&hub, REFUSED).is_empty());
        running.stop().await?;
    }
    Ok(())
}

/// #3389: the owner adds a name to `hold_labels` once the attempt is saved,
/// before or after its second check. The label is on already.
#[tokio::test]
async fn a_name_added_to_hold_labels_after_the_save_stops_the_push() -> Result<()> {
    for after_the_check in [false, true] {
        let (fleet, hub) = Fleet::on_memory(Played::Pass).await?;
        fleet.publish(&fleet.facts().await?).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        let file = fleet.dir.path().join("host.toml");
        let before = std::fs::read_to_string(&file)?;
        let held = before.replacen("[lander]\n", "[lander]\nhold_labels=['tier-2']\n", 1);
        assert_ne!(held, before);
        // Both checks held once it says ready: the last reads follow.
        let point = match after_the_check {
            true => format!("get:{}", adaptor::key(34)),
            false => format!("put:{KEY}"),
        };
        let act = async {
            loop {
                let call = hub.gate(&point);
                call.reached().await;
                let now = match after_the_check {
                    true => readies(&hub) == 1,
                    false => saved(&hub),
                };
                if now {
                    std::fs::write(&file, &held)?;
                    call.open();
                    break;
                }
                call.open();
            }
            let missed = |hub: &MemoryHub| {
                let mut writes = hub.writes().into_iter();
                writes.any(|w| w.name == KEY && w.value["attempt"]["state"] == "Missed")
            };
            hub.until(|hub| missed(hub) || landed(hub)).await;
            assert!(!landed(&hub), "{after_the_check}");
            wake(&fleet, "read-held").await?;
            hub.until(|hub| held_by(hub, "tier-2") || landed(hub)).await;
            assert!(!landed(&hub), "{after_the_check}");
            assert!(attempts(&fleet.rig.primary).is_empty());
            assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
            assert_eq!(readies(&hub), usize::from(after_the_check));
            std::fs::write(&file, &before)?;
            wake(&fleet, "read-free").await?;
            hub.until(landed).await;
            Ok::<_, anyhow::Error>(())
        };
        tokio::select! {
            biased;
            done = act => done?,
            ended = lander.work() => panic!("{ended:?}"),
        }
        assert!(stated(&hub, REFUSED).is_empty());
        running.stop().await?;
    }
    Ok(())
}

/// Only the read asked for by the attempt shows the label. The first status after that request
/// is the decision of the attempt, whatever wakes the next look, and names the label.
#[tokio::test]
async fn a_label_first_shown_by_the_attempts_own_read_is_named() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Played::Pass).await?;
    fleet.adaptor.on_result(|doc| {
        if doc["read"]["refresh"]["asks"].is_array() {
            doc["read"]["subjects"][0]["labels"]["names"] = json!(["tier-2", "freeze"]);
        }
    });
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    // Any other end of the attempt ends the wait as well, and fails below.
    let over = |hub: &MemoryHub| {
        let tries = tries(hub);
        // A second request takes the statuses after it, so it ends the wait too.
        let decided = tries.len() > 1 || tries.first().is_some_and(|t| !t.said.is_empty());
        decided || saved(hub) || landed(hub) || !stated(hub, REFUSED).is_empty()
    };
    until(&lander, &hub, over).await;
    let tries = tries(&hub);
    assert_eq!(tries.len(), 1);
    let decision = tries[0].said.first().expect("a decision of the attempt");
    let why = "held by the pull request's label freeze";
    assert_eq!(row(decision, 7), ("fails", why));
    assert!(!saved(&hub) && !landed(&hub) && stated(&hub, REFUSED).is_empty());
    assert_eq!((readies(&hub), fleet.adaptor.asked()), (0, 1));
    assert!(attempts(&fleet.rig.primary).is_empty());
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    running.stop().await?;
    Ok(())
}

/// Line 1 of the last status, with the refusal that it became.
fn refused_on_line_one(hub: &MemoryHub, why: &str) {
    let refused = stated(hub, REFUSED).pop().unwrap();
    assert_eq!(refused.body["failure"], "blocked");
    assert_eq!(refused.body["kind"], "BLOCKED");
    assert_eq!(refused.body["retry"], false);
    let line = refused.body["line"].as_str().unwrap();
    assert!(line.contains(why), "{line}");
    let last = stated(hub, STATUS).pop().unwrap();
    assert_eq!(row(&last, 1), ("fails", why));
}

/// A comment closes a second issue, without any risk-high. The forge drops
/// its record once the comment is edited, and the next ask lands.
#[tokio::test]
async fn a_second_closing_issue_in_the_risk_document_refuses_until_it_is_gone() -> Result<()> {
    for (full, number, name) in [
        ("acme/demo", 99, "#99"),
        ("team/demo", 12, "team/demo#12"),
        ("acme/tools", 12, "acme/tools#12"),
    ] {
        let (fleet, hub) = Fleet::on_memory(Played::Pass).await?;
        fleet.adaptor.on_result(move |doc| {
            let task = doc["read"]["task"].clone();
            let closing = &mut doc["read"]["closing"]["references"];
            closing.as_array_mut().unwrap().push(task);
            closes(doc, subject(full, number, &[]));
        });
        fleet.publish(&fleet.facts().await?).await?;
        let (lander, running) = fleet.start(fleet.site()).await?;
        fleet.ask("coordinator", fleet.landing()).await?;
        let over = |hub: &MemoryHub| !stated(hub, REFUSED).is_empty() || landed(hub);
        until(&lander, &hub, over).await;
        let why = format!(
            "the title, the description or a comment would close {name}, which is not the task"
        );
        refused_on_line_one(&hub, &why);
        // Neither a build nor a read of the forge was worth it.
        assert!(stated(&hub, "req.builder.run").is_empty());
        assert_eq!(fleet.adaptor.asked(), 0);
        assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);

        fleet.adaptor.on_result(|_| {});
        let head = &fleet.rig.staged.head;
        fleet.adaptor.refresh(34, head, None).await?;
        let again = fleet.landing().id("land-again");
        fleet.ask("coordinator", again).await?;
        until(&lander, &hub, landed).await;
        assert_eq!(stated(&hub, REFUSED).len(), 1);
        running.stop().await?;
    }
    Ok(())
}

/// The task and a pull request are named by closing keywords.
#[tokio::test]
async fn a_closing_reference_to_the_task_or_a_pull_request_lands() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Played::Pass).await?;
    fleet.adaptor.on_result(|doc| {
        let pull = json!({"full_repo":"acme/demo","number":39});
        let pull = json!({"named":pull,"is":"pull-request","to":pull});
        let task = doc["read"]["task"].clone();
        doc["read"]["closing"]["references"] = json!([task, pull]);
    });
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let over = |hub: &MemoryHub| !stated(hub, REFUSED).is_empty() || landed(hub);
    until(&lander, &hub, over).await;
    assert!(stated(&hub, REFUSED).is_empty() && landed(&hub));
    running.stop().await?;
    Ok(())
}

/// The keyword is written after the last event: only the read asked for by
/// the attempt shows it. That attempt pushes nothing, and the ask ends.
#[tokio::test]
async fn a_closing_issue_first_shown_by_the_attempts_own_read_refuses() -> Result<()> {
    let (fleet, hub) = Fleet::on_memory(Played::Pass).await?;
    fleet.adaptor.on_result(|doc| {
        if doc["read"]["refresh"]["asks"].is_array() {
            closes(doc, subject("acme/demo", 99, &[]));
        }
    });
    fleet.publish(&fleet.facts().await?).await?;
    let (lander, running) = fleet.start(fleet.site()).await?;
    fleet.ask("coordinator", fleet.landing()).await?;
    let over = |hub: &MemoryHub| !stated(hub, REFUSED).is_empty() || landed(hub);
    let act = async {
        hub.until(|_| fleet.adaptor.asked() == 1).await;
        wake(&fleet, "read-again").await?;
        hub.until(over).await;
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        done = act => done?,
        ended = lander.work() => panic!("{ended:?}"),
    }
    let why = "the title, the description or a comment would close #99, which is not the task";
    refused_on_line_one(&hub, why);
    assert!(attempts(&fleet.rig.primary).is_empty());
    assert_eq!((readies(&hub), fleet.adaptor.asked()), (0, 1));
    assert_eq!(fleet.on(MAIN).await?, fleet.rig.staged.main);
    running.stop().await?;
    Ok(())
}
