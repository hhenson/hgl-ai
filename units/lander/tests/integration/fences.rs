//! Interleave changes after the fenced save and before receiver acceptance.
use super::*;

pub(super) async fn ready(hub: &MemoryHub, r: &Rig) -> Result<(Journal, Peers)> {
    let (msg, _, peers) = dispatch_inputs(r, hub).await?;
    hub.connect("rules")
        .doc_create("doc.rules.rules", serde_json::from_str(DEC14)?)
        .await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h, "demo", "first", TTL).await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    Ok((journal, peers))
}

const NO_RECEIVER: &str = "the forge has no receiver that checks a landing";

async fn missed(journal: &mut Journal, r: &Rig) -> Result<()> {
    assert!(journal.record().is_some());
    assert!(journal.queue().asks()[0].under_way);
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
    assert!(journal.recover(&r.restart().await?).await?.is_none());
    assert!(!journal.queue().asks()[0].under_way);
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    Ok(())
}

#[tokio::test]
async fn a_stale_pull_ref_cannot_hide_source_movement_or_deletion() -> Result<()> {
    change_head_at_acceptance(Change::MoveSource).await?;
    change_head_at_acceptance(Change::DeleteSource).await
}

#[tokio::test]
async fn a_return_to_the_same_source_sha_cannot_restore_the_original_visit() -> Result<()> {
    change_head_at_acceptance(Change::Return).await
}

#[tokio::test]
async fn the_receiver_requires_the_visit_guard() -> Result<()> {
    change_head_at_acceptance(Change::DeleteVisit).await
}

#[tokio::test]
async fn another_pr_with_the_same_source_cannot_use_the_binding() -> Result<()> {
    let r = Rig::new().await?;
    r.primary
        .run_checked(
            &["update-ref", "refs/pull/35/head", &r.staged.head],
            None,
            None,
        )
        .await?;
    let other = r
        .remote
        .stage(35, &r.staged.main, &r.staged.head, Time::UNIX_EPOCH)
        .await?;
    let err = r.push(&r.remote, &other, &r.mark).await.unwrap_err();
    assert!(err.to_string().contains("another visit"), "{err}");
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
    Ok(())
}

#[derive(Clone, Copy)]
enum Change {
    MoveSource,
    DeleteSource,
    Return,
    DeleteVisit,
}

async fn change_head_at_acceptance(change: Change) -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (mut journal, peers) = ready(&hub, &r).await?;
    let other = commit(&r.primary, &[&r.staged.head], "next").await?;
    let pull = "refs/pull/34/head";
    let source = SOURCE;
    let guard = VISIT;
    let head = &r.staged.head;
    let visit = &r.visit;
    let third;
    // Isolate each comparison. In the return case the fixture changes
    // the source and its visit together twice, with no new EVT delivery.
    let (writes, expected) = match change {
        Change::MoveSource => (
            vec![format!("update {source} {other} {head}")],
            [Some(head), Some(&other), Some(visit)],
        ),
        Change::DeleteSource => (
            vec![format!("delete {source} {head}")],
            [Some(head), None, Some(visit)],
        ),
        Change::DeleteVisit => (
            vec![format!("delete {guard} {visit}")],
            [Some(head), Some(head), None],
        ),
        Change::Return => {
            let second = commit(&r.primary, &[visit], "visit-2").await?;
            third = commit(&r.primary, &[&second], "visit-3").await?;
            (
                vec![
                    format!("update {source} {other} {head}\nupdate {guard} {second} {visit}"),
                    format!("update {source} {head} {other}\nupdate {guard} {third} {second}"),
                ],
                [Some(head), Some(head), Some(&third)],
            )
        }
    };
    let calls = std::cell::Cell::new(0);
    let position = async || {
        calls.set(calls.get() + 1);
        // The third is the lander's last look. Only the receiver can see a
        // move from here on.
        if calls.get() == 3 {
            for write in &writes {
                r.primary
                    .run_checked(
                        &["update-ref", "--stdin"],
                        None,
                        Some(format!("{write}\n").as_bytes()),
                    )
                    .await?;
            }
        }
        Ok(9)
    };
    let err = journal
        .attempt(
            &r.remote,
            r.staged.clone(),
            r.mark.clone(),
            &peers.gate(),
            position,
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("the source branch"), "{err}");
    assert_eq!(calls.get(), 3);
    for (name, value) in [pull, source, guard].into_iter().zip(expected) {
        assert_eq!(
            r.remote
                .ws
                .remote_ref(&r.remote.forge, name)
                .await?
                .as_ref(),
            value,
            "{name}"
        );
    }
    let event = journal.record().unwrap().landed_id();
    missed(&mut journal, &r).await?;
    assert!(hub.connect("lander").fetch(&event).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn a_forge_without_a_receiver_takes_no_mark_and_no_landing() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (mut journal, peers) = ready(&hub, &r).await?;
    let remote = Remotes::new(r.remote.forge.clone(), r.remote.mirror.clone()).await?;
    let staged = remote
        .stage(34, &r.staged.main, &r.staged.head, Time::UNIX_EPOCH)
        .await?;
    std::fs::remove_file(r.primary.path().join("hooks/pre-receive"))?;
    let err = remote.advance_mark().await.unwrap_err();
    assert!(err.to_string().contains(NO_RECEIVER), "{err}");
    let before = journal.queue().document();
    let err = journal
        .attempt(&remote, staged, r.mark.clone(), &peers.gate(), async || {
            Ok(9)
        })
        .await
        .unwrap_err();
    assert!(err.to_string().contains(NO_RECEIVER), "{err}");
    // The questions that it took are gone again.
    let refs = ["for-each-ref", "refs/lander/probe"];
    assert_eq!(r.primary.run_checked(&refs, None, None).await?, "");
    assert_eq!(journal.queue().document(), before);
    assert!(journal.record().is_none());
    assert!(hub.connect("lander").doc_get(KEY).await?.unwrap().value["attempt"].is_null());
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
    Ok(())
}

#[tokio::test]
async fn a_blocking_event_during_the_final_question_scan_invalidates_the_prefix() -> Result<()> {
    scan_race(false).await
}

#[tokio::test]
async fn replacing_one_open_question_with_another_cannot_clear_the_gate() -> Result<()> {
    scan_race(true).await
}

#[tokio::test]
async fn changes_during_the_post_save_rules_read_block_acceptance_without_an_event() -> Result<()> {
    #[derive(Clone, Copy)]
    enum Write {
        Replace(&'static str, &'static str, &'static str),
        Freeze,
        Settings,
    }
    let build = Write::Replace(
        "builder",
        "doc.builder.build.20261220-070100-ab0005",
        "20261220-070100-ab0007",
    );
    let run = Write::Replace(
        "tester",
        "doc.tester.run.20261220-070200-cd0005",
        "20261220-070200-cd0007",
    );
    for (write, reuse, why) in [
        (build, false, "work changed during gate"),
        (run, false, "work changed during gate"),
        (build, true, "work changed during gate"),
        (run, true, "work changed during gate"),
        (Write::Freeze, false, "repository frozen at rules r"),
        (Write::Settings, false, "landing settings changed"),
    ] {
        let (hub, _) = MemoryHub::scripted();
        let r = Rig::new().await?;
        let (mut journal, mut peers) = ready(&hub, &r).await?;
        if reuse {
            restate(&hub, &mut peers).await?;
        }
        let first = std::cell::Cell::new(true);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let send = std::cell::RefCell::new(Some(tx));
        let position = async || {
            if !first.replace(false)
                && let Some(tx) = send.borrow_mut().take()
            {
                assert!(tx.send(hub.gate("get:doc.rules.rules")).is_ok());
            }
            Ok(peers.events.len() as u64)
        };
        let gate = peers.gate();
        let dispatch =
            journal.attempt(&r.remote, r.staged.clone(), r.mark.clone(), &gate, position);
        let replace = async {
            // The gate has already compared the work revisions. Stop the
            // producer after its first replacement write, before any EVT.
            let held = rx.await.unwrap();
            held.reached().await;
            match write {
                Write::Replace(owner, key, replacement) => {
                    let h = hub.connect(owner);
                    let mut doc = h.doc_get(key).await.unwrap().unwrap();
                    doc.value["replaced"] = json!({"by":replacement});
                    h.doc_update(key, doc.value, doc.revision).await.unwrap();
                }
                Write::Freeze => {
                    let h = hub.connect("rules");
                    let key = "doc.rules.rules";
                    let rev = h.doc_get(key).await.unwrap().unwrap().revision;
                    h.doc_update(key, frozen_rules().unwrap(), rev)
                        .await
                        .unwrap();
                }
                Write::Settings => std::fs::write(peers.settings.path(), "").unwrap(),
            }
            held.open();
        };
        let err = {
            tokio::pin!(dispatch);
            tokio::select! {
                result = &mut dispatch => panic!("ended before rules read {result:?}"),
                () = replace => dispatch.await.unwrap_err(),
            }
        };
        assert!(err.to_string().contains(why), "{err}");
        let id = journal.record().unwrap().landed_id();
        missed(&mut journal, &r).await?;
        assert!(hub.connect("lander").fetch(&id).await?.is_none());
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum Late {
    Replace(&'static str, &'static str),
    Freeze,
    Settings,
}

async fn write_late(hub: &MemoryHub, peers: &Peers, write: Late) {
    match write {
        Late::Replace(owner, key) => {
            let h = hub.connect(owner);
            let mut doc = h.doc_get(key).await.unwrap().unwrap();
            doc.value["replaced"] = json!({"by":"20261220-070100-ab0009"});
            h.doc_update(key, doc.value, doc.revision).await.unwrap();
        }
        Late::Freeze => {
            let h = hub.connect("rules");
            let key = "doc.rules.rules";
            let rev = h.doc_get(key).await.unwrap().unwrap().revision;
            h.doc_update(key, frozen_rules().unwrap(), rev)
                .await
                .unwrap();
        }
        Late::Settings => std::fs::write(peers.settings.path(), "").unwrap(),
    }
}

// After transfer, hold one read of the first final pass. Each write
// touches a dependency that pass has already compared, with no EVT.
#[tokio::test]
async fn writes_during_the_final_pass_block_acceptance_with_both_refs_unchanged() -> Result<()> {
    const BUILD: &str = "doc.builder.build.20261220-070100-ab0005";
    const RESTATED: &str = "doc.builder.build.20261220-070100-ab0006";
    const RUN: &str = "doc.tester.run.20261220-070200-cd0005";
    const LEASE: &str = "get:doc.lander.dispatch.demo";
    let tester = "get:doc.tester.run.20261220-070200-cd0005";
    let work = "work changed during gate";
    let rules = "rules changed during gate";
    let settings = "landing settings changed";
    // The post-save check reads the tester record once before the fence.
    // The final lease refresh is the first lease read after that check.
    // The final local checks follow the fourth tail read.
    for (point, skip, write, reuse, why) in [
        (tester, 1, Late::Replace("builder", BUILD), false, work),
        (tester, 1, Late::Replace("builder", BUILD), true, work),
        (tester, 1, Late::Replace("builder", RESTATED), true, work),
        (tester, 1, Late::Freeze, false, rules),
        (LEASE, 0, Late::Settings, false, settings),
        (LEASE, 0, Late::Freeze, false, rules),
        (LEASE, 0, Late::Replace("tester", RUN), false, work),
    ] {
        let case = format!("{point} {write:?} {reuse}");
        let (hub, _) = MemoryHub::scripted();
        let r = Rig::new().await?;
        let (mut journal, mut peers) = ready(&hub, &r).await?;
        if reuse {
            restate(&hub, &mut peers).await?;
        }
        let calls = std::cell::Cell::new(0);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let send = std::cell::RefCell::new(Some(tx));
        let position = async || {
            calls.set(calls.get() + 1);
            if calls.get() == 2 {
                let gates: Vec<_> = (0..=skip).map(|_| hub.gate(point)).collect();
                assert!(send.borrow_mut().take().unwrap().send(gates).is_ok());
            }
            Ok(peers.events.len() as u64)
        };
        let gate = peers.gate();
        let dispatch =
            journal.attempt(&r.remote, r.staged.clone(), r.mark.clone(), &gate, position);
        let interleave = async {
            let gates = rx.await.unwrap();
            let (held, passed) = gates.split_last().unwrap();
            for g in passed {
                g.reached().await;
                g.open();
            }
            held.reached().await;
            write_late(&hub, &peers, write).await;
            held.open();
        };
        let err = {
            tokio::pin!(dispatch);
            tokio::select! {
                result = &mut dispatch => panic!("ended before the final pass {case} {result:?}"),
                () = interleave => dispatch.await.unwrap_err(),
            }
        };
        assert!(err.to_string().contains(why), "{case}: {err}");
        assert_eq!(calls.get(), 3, "{case}");
        let id = journal.record().unwrap().landed_id();
        missed(&mut journal, &r).await?;
        assert!(hub.connect("lander").fetch(&id).await?.is_none());
    }
    Ok(())
}

// The third tail read is the last await but one: the documents follow.
// Each publisher stops after its document write, before any EVT.
#[tokio::test]
async fn writes_during_the_last_tail_read_block_acceptance_without_an_event() -> Result<()> {
    const BUILD: &str = "doc.builder.build.20261220-070100-ab0005";
    const RESTATED: &str = "doc.builder.build.20261220-070100-ab0006";
    const RUN: &str = "doc.tester.run.20261220-070200-cd0005";
    const REUSED_RUN: &str = "doc.tester.run.20261220-070200-cd0006";
    let work = "work changed during gate";
    for (write, reuse, why) in [
        (Late::Replace("builder", BUILD), false, work),
        (Late::Replace("tester", RUN), false, work),
        (Late::Replace("builder", BUILD), true, work),
        (Late::Replace("builder", RESTATED), true, work),
        (Late::Replace("tester", REUSED_RUN), true, work),
        (Late::Freeze, false, "rules changed during gate"),
        (Late::Freeze, true, "rules changed during gate"),
    ] {
        let case = format!("{write:?} {reuse}");
        let (hub, _) = MemoryHub::scripted();
        let r = Rig::new().await?;
        let (mut journal, mut peers) = ready(&hub, &r).await?;
        if reuse {
            restate(&hub, &mut peers).await?;
        }
        let calls = std::cell::Cell::new(0);
        let tail = peers.events.len() as u64;
        let position = async || {
            calls.set(calls.get() + 1);
            if calls.get() == 3 {
                write_late(&hub, &peers, write).await;
            }
            Ok(tail)
        };
        let err = journal
            .attempt(
                &r.remote,
                r.staged.clone(),
                r.mark.clone(),
                &peers.gate(),
                position,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains(why), "{case}: {err}");
        assert_eq!(calls.get(), 3, "{case}");
        let id = journal.record().unwrap().landed_id();
        missed(&mut journal, &r).await?;
        assert!(hub.connect("lander").fetch(&id).await?.is_none());
    }
    Ok(())
}

async fn expire_and_take_over(
    hub: &MemoryHub,
    journal: &mut Journal,
    r: &Rig,
    err: anyhow::Error,
) -> Result<()> {
    assert!(err.to_string().contains("lost dispatch lease"), "{err}");
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
    let id = journal.record().unwrap().landed_id();
    let h = Arc::new(hub.connect("lander"));
    let mut next = Journal::acquire(h.clone(), "demo", "second", TTL).await?;
    missed(&mut next, r).await?;
    assert!(h.fetch(&id).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn a_final_tail_read_that_outlives_the_lease_cannot_submit() -> Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (mut journal, peers) = ready(&hub, &r).await?;
    let calls = std::cell::Cell::new(0);
    let position = async || {
        calls.set(calls.get() + 1);
        if calls.get() == 3 {
            clock.advance(TTL);
        }
        Ok(peers.events.len() as u64)
    };
    let err = journal
        .attempt(
            &r.remote,
            r.staged.clone(),
            r.mark.clone(),
            &peers.gate(),
            position,
        )
        .await
        .unwrap_err();
    assert_eq!(calls.get(), 3);
    expire_and_take_over(&hub, &mut journal, &r, err).await
}

// At the last tail read the settings file becomes a FIFO, so the final
// comparison is its only reader. The writer lets the lease expire, then
// supplies the same bytes. If dispatch stops before that read, the test
// cancels the writer and opens the FIFO itself to release it.
#[tokio::test]
async fn unchanged_settings_that_arrive_after_expiry_cannot_submit() -> Result<()> {
    #[derive(Default)]
    struct Rendezvous {
        opened: bool,
        cancelled: bool,
    }
    type Writer = std::thread::JoinHandle<std::io::Result<()>>;
    let (hub, clock) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (mut journal, peers) = ready(&hub, &r).await?;
    let path = peers.settings.path().to_owned();
    let bytes = std::fs::read(&path)?;
    let state = Arc::new(std::sync::Mutex::new(Rendezvous::default()));
    let writer: std::cell::RefCell<Option<Writer>> = std::cell::RefCell::new(None);
    let calls = std::cell::Cell::new(0);
    let position = async || {
        calls.set(calls.get() + 1);
        if calls.get() == 3 {
            std::fs::remove_file(&path)?;
            let made = std::process::Command::new("mkfifo").arg(&path).status()?;
            assert!(made.success());
            let (path, bytes, clock, state) =
                (path.clone(), bytes.clone(), clock.clone(), state.clone());
            *writer.borrow_mut() = Some(std::thread::spawn(move || {
                // Opening blocks until some reader opens the file.
                let mut f = std::fs::OpenOptions::new().write(true).open(&path)?;
                {
                    let mut state = state.lock().unwrap();
                    if state.cancelled {
                        return Ok(());
                    }
                    state.opened = true;
                }
                clock.advance(TTL);
                std::io::Write::write_all(&mut f, &bytes)
            }));
        }
        Ok(peers.events.len() as u64)
    };
    let result = journal
        .attempt(
            &r.remote,
            r.staged.clone(),
            r.mark.clone(),
            &peers.gate(),
            position,
        )
        .await;
    // Never wait on a writer that no reader has met.
    let read = match writer.take() {
        None => false,
        Some(writer) => {
            let unopened = {
                let mut state = state.lock().unwrap();
                state.cancelled = !state.opened;
                state.cancelled
            };
            if unopened {
                drop(std::fs::read(&path)?);
            }
            writer.join().unwrap()?;
            !unopened
        }
    };
    let err = result.unwrap_err();
    assert!(err.to_string().contains("lost dispatch lease"), "{err}");
    assert!(read, "dispatch stopped before the final settings read");
    assert_eq!(calls.get(), 3);
    expire_and_take_over(&hub, &mut journal, &r, err).await
}

async fn scan_race(replace: bool) -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (mut journal, peers) = ready(&hub, &r).await?;
    for m in &peers.events {
        let place = hub.inject(
            &m.env.kind,
            serde_json::to_vec(&json!({"env":m.env,"body":m.body}))?,
        );
        assert_eq!(place, m.place);
    }
    let owner = hub.connect("owner");
    let question = |id: &str, state: &str| {
        json!({
            "id":id,"kind":"question","title":"choice","state":state,"issue":"demo#34",
            "seat":"seat-a","created_at":"20261127T100000Z","updated_at":"20261127T100000Z","seq":1
        })
    };
    // The first key lets us interrupt the scan after listing and before
    // reading A. Leave this key unchanged across both checks.
    owner
        .doc_create(
            "doc.owner.thread.q-0123abca",
            question("q-0123abca", "answered"),
        )
        .await?;
    let first = std::cell::Cell::new(true);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let send = std::cell::RefCell::new(Some(tx));
    let position = async || {
        if !first.replace(false) && send.borrow().is_some() {
            let rev = if replace {
                Some(
                    owner
                        .doc_create(
                            "doc.owner.thread.q-0123abcb",
                            question("q-0123abcb", "open"),
                        )
                        .await?,
                )
            } else {
                None
            };
            let gate = hub.gate("get:doc.owner.thread.q-0123abca");
            assert!(send.borrow_mut().take().unwrap().send((gate, rev)).is_ok());
        }
        Ok(last_event(&hub))
    };
    let gate = peers.gate();
    let dispatch = journal.attempt(&r.remote, r.staged.clone(), r.mark.clone(), &gate, position);
    let interrupt = async {
        let (held, rev) = rx.await.unwrap();
        held.reached().await;
        if let Some(rev) = rev {
            owner
                .doc_create(
                    "doc.owner.thread.q-0123abcc",
                    question("q-0123abcc", "open"),
                )
                .await
                .unwrap();
            owner
                .doc_update(
                    "doc.owner.thread.q-0123abcb",
                    question("q-0123abcb", "answered"),
                    rev,
                )
                .await
                .unwrap();
        } else {
            let mut blocking = peers.events[8].clone();
            blocking.env.id = "new-blocking-count".into();
            blocking.body["blocking"] = json!(1);
            let sent = hub
                .connect("forge")
                .publish(jetstream::draft(&blocking))
                .await
                .unwrap();
            assert_eq!(sent.place.seq, 10);
        }
        held.open();
    };
    let err = {
        tokio::pin!(dispatch);
        tokio::select! {
            result = &mut dispatch => panic!("ended before owner scan {result:?}"),
            () = interrupt => dispatch.await.unwrap_err(),
        }
    };
    let why = if replace {
        "owner thread set changed"
    } else {
        "landing evidence is not current"
    };
    assert!(err.to_string().contains(why), "{err}");
    missed(&mut journal, &r).await
}

fn copy(peers: &mut Peers, original: usize) -> &mut Message {
    let mut next = peers.events[original - 1].clone();
    next.place.seq = peers.events.len() as u64 + 1;
    next.env.id = format!("fresh-{}", next.place.seq);
    peers.events.push(next);
    peers.events.last_mut().unwrap()
}

async fn restate(hub: &MemoryHub, peers: &mut Peers) -> Result<()> {
    for (seq, owner, kind, id) in [
        (7, "builder", "build", "20261220-070100-ab0006"),
        (8, "tester", "run", "20261220-070200-cd0006"),
    ] {
        let h = hub.connect(owner);
        let key = format!("doc.{owner}.{kind}");
        let event = copy(peers, seq);
        let old = event.body["id"].as_str().unwrap();
        let mut doc = h.doc_get(&format!("{key}.{old}")).await?.unwrap().value;
        let reuse = json!({"from":old,"host":doc["host"],"how":"pass"});
        for b in [&mut doc, &mut event.body] {
            b["id"] = json!(id);
            b["reused"] = reuse.clone();
        }
        let place = event.place.seq;
        let work = peers.work.values_mut().next().unwrap();
        if owner == "builder" {
            doc["asked"]["request"]["body"]["id"] = json!(id);
            doc["asked"]["request"]["env"]["id"] = json!("new-gate");
            work.build = place;
        } else {
            let build = &peers.events[work.build as usize - 1];
            doc["asked"]["event"]["id"] = json!(build.env.id);
            doc["asked"]["event"]["build"] = build.body["id"].clone();
            doc["build"] = build.body["id"].clone();
            peers.events.last_mut().unwrap().body["build"] = doc["build"].clone();
            work.verdict = place;
        }
        h.doc_create(&format!("{key}.{id}"), doc).await?;
    }
    Ok(())
}

#[tokio::test]
async fn returning_to_the_same_head_requires_new_originals_but_allows_restatements() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (mut journal, mut peers) = ready(&hub, &r).await?;
    let file = peers.settings.path().to_owned();
    let settings =
        std::fs::read_to_string(&file)?.replace("tier3_paths=[]", "tier3_paths=[]\nowner_bar=true");
    std::fs::write(&file, settings)?;
    let mut signoff = Message::decode(
        include_bytes!(
            "../../../../contracts/roles/evt.roles.signoff.v2.examples/ok/v3-architect.json"
        ),
        Place::new("EVT", 10),
    )
    .unwrap();
    signoff.env.seat = Some("architect".into());
    signoff.env.about = peers.events[8].env.about.clone();
    signoff.body["pr"] = json!(34);
    signoff.body["head"] = json!(r.staged.head);
    signoff.body["main"] = json!(r.staged.main);
    peers.events.push(signoff);
    for (push, head) in [(71, "b".repeat(40)), (72, r.staged.head.clone())] {
        let sync = copy(&mut peers, 3);
        sync.env.about.as_mut().unwrap().head = Some(head);
        sync.body["kind"] = json!("pull-request-synchronized");
        sync.body["push"] = json!(push);
    }
    for original in [2, 4, 9, 6, 10, 7, 8] {
        copy(&mut peers, original);
    }
    let check = async |journal: &mut Journal, peers: &Peers, why: &str| {
        let err = journal
            .attempt(
                &r.remote,
                r.staged.clone(),
                r.mark.clone(),
                &peers.gate(),
                async || Ok(peers.events.len() as u64),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains(why), "{err}");
        assert!(journal.record().is_none());
    };
    let mut no_count = peers.events[14].clone();
    no_count.env.about.as_mut().unwrap().pr = Some(35);
    let count = std::mem::replace(&mut peers.events[14], no_count);
    check(&mut journal, &peers, "missing blocking thread count").await;
    peers.events[14] = count;
    let target = Target {
        repo: "demo",
        pr: 34,
        issue: 12,
        head: &r.staged.head,
        main: &r.staged.main,
    };
    let facts = Checked::check(
        target,
        &[],
        &peers.events,
        |s| s == r.staged.main,
        |_| unreachable!(),
        |_, _| false,
    )
    .map_err(anyhow::Error::msg)?;
    assert!(facts.receipts.is_empty());
    check(&mut journal, &peers, "first missing").await;
    let fresh = copy(&mut peers, 6);
    fresh.body["receipt_checkout"]["request"] = json!(21);
    let seq = fresh.place.seq;
    check(&mut journal, &peers, "predates current PR visit").await;
    // New envelopes at 18 and 19 still name the previous build/run.
    let work = peers.work.values_mut().next().unwrap();
    work.build = 18;
    work.verdict = 19;
    check(&mut journal, &peers, "predates current PR visit").await;
    restate(&hub, &mut peers).await?;
    let work = peers.work.values_mut().next().unwrap();
    let verdict = std::mem::replace(&mut work.verdict, 19);
    check(&mut journal, &peers, "predates current PR visit").await;
    peers.work.values_mut().next().unwrap().verdict = verdict;
    check(&mut journal, &peers, "missing architect signoff").await;
    assert_eq!(r.primary.resolve_commit(MAIN).await?, r.staged.main);
    assert_eq!(r.primary.resolve_commit(MARK).await?, r.mark);
    copy(&mut peers, 10).body["evidence"] = json!("reviewed the returning head");
    copy(&mut peers, 12); // Same push comparison again, not a further visit.
    peers.events.reverse();
    journal
        .attempt(
            &r.remote,
            r.staged.clone(),
            r.mark.clone(),
            &peers.gate(),
            async || Ok(peers.events.len() as u64),
        )
        .await?;
    let id = journal.record().unwrap().landed_id();
    journal.finish(&r.remote).await?;
    let landed = hub.connect("lander").fetch(&id).await?.unwrap();
    assert_eq!(landed.body["review"]["stages"][0]["seq"], seq);
    Ok(())
}

#[path = "fences/repository.rs"]
mod repository;

/// Whether an ask was saved is known without the lease, once the document has
/// moved past the revision that the save was sent at.
#[tokio::test]
async fn a_save_is_read_without_the_lease() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (msg, _, _) = dispatch_inputs(&r, &hub).await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    let sent = journal.revision();
    // The save can still arrive.
    let saved = Journal::saved(h.as_ref(), "demo", sent, &msg).await?;
    assert!(matches!(saved, Saved::Unknown));
    let mut later = msg.clone();
    later.env.id = "land-later".into();
    later.place.seq += 1;
    let mut last = later.clone();
    last.env.id = "land-last".into();
    last.place.seq += 1;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let saved = Journal::saved(h.as_ref(), "demo", sent, &msg).await?;
    assert!(matches!(saved, Saved::Taken(q, by) if by == msg.env.id && q.accepted(&msg)));
    let saved = Journal::saved(h.as_ref(), "demo", sent, &later).await?;
    assert!(matches!(saved, Saved::No));
    // It is also known once it has left the dispatch document.
    for next in [&later, &last] {
        let a = journal.queue().asks()[0].clone();
        let item = json!({"repo":a.repo,"pr":a.pr,"head":a.head,"id":a.request,"at":a.revision});
        journal.withdraw(&item).await?;
        journal.enqueue(next, Time::UNIX_EPOCH).await?;
    }
    let saved = Journal::saved(h.as_ref(), "demo", sent, &msg).await?;
    assert!(matches!(saved, Saved::Taken(q, by) if by == msg.env.id && !q.accepted(&msg)));
    Ok(())
}

/// The kit can run a way again after a later one, also in another run.
#[tokio::test]
async fn an_earlier_drop_keeps_its_answer_after_a_later_one() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (msg, _, _) = dispatch_inputs(&r, &hub).await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    let mut later = msg.clone();
    later.env.id = "land-later".into();
    later.place.seq += 1;
    let evt = h.stream_state("evt.>").await?;
    let mut drops = Vec::new();
    for (by, ask) in [("drop-1", &msg), ("drop-2", &later)] {
        journal.enqueue(ask, Time::UNIX_EPOCH).await?;
        let a = journal.queue().asks()[0].clone();
        let item = json!({"repo":a.repo,"pr":a.pr,"head":a.head,"id":a.request,"at":a.revision});
        let dropped = journal.drop_ask(by, &item, &evt, &|| Ok(())).await?;
        assert_eq!(dropped, Some((a, Withdrawal::Removed)));
        drops.push((by, item, dropped));
    }
    journal.release().await?;
    let mut next = Journal::acquire(h, "demo", "next", TTL).await?;
    for (by, item, dropped) in drops {
        assert_eq!(
            next.drop_ask(by, &item, &evt, &|| Ok(())).await?,
            dropped,
            "{by}"
        );
    }
    Ok(())
}

/// Push the head of this ask for an override, which needs no evidence.
async fn push_over(
    journal: &mut Journal,
    r: &Rig,
    a: &hgl_ai_lander::queue::LandAsk,
) -> Result<()> {
    let ask = hgl_ai_lander::queue::LandAsk {
        request: "merge-1".into(),
        under_way: true,
        ..a.clone()
    };
    let over = hgl_ai_lander::journal::Over {
        by: "operator".into(),
        reason: "no reviewer".into(),
        unmet: Vec::new(),
        units: Vec::new(),
    };
    let visit = visit_of(&r.visit, 34);
    let answered = (r.receiver.as_str(), visit.as_str());
    let (staged, mark) = (r.staged.clone(), r.mark.clone());
    journal
        .dispatch_over(&r.remote, ask, staged, mark, answered, over, &|| Ok(()))
        .await
}

/// hgl-ai#5255: a holder writes the document of a fence before its save confirms the lease.
/// That write is held up while the next holder lands the pull request, which ends the fence.
#[tokio::test]
async fn a_late_write_of_a_former_holder_brings_back_no_fence() -> Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (msg, _, _) = dispatch_inputs(&r, &hub).await?;
    let h = Arc::new(hub.connect("lander"));
    let mut first = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    first.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let a = first.queue().asks()[0].clone();
    let item = json!({"repo":a.repo,"pr":a.pr,"head":a.head,"id":a.request,"at":a.revision});
    let evt = h.stream_state("evt.>").await?;
    let dropped = first.drop_ask("drop-1", &item, &evt, &|| Ok(())).await?;
    assert!(dropped.is_some());
    let key = format!("doc.lander.fence.demo.{}.{}.{}", a.pr, a.task(), a.head);
    let held = hub.gate(&format!("create:{key}"));
    let mut later = msg.clone();
    later.env.id = "land-later".into();
    later.place.seq += 1;
    let (late, next) = tokio::join!(first.enqueue(&later, Time::UNIX_EPOCH), async {
        held.reached().await;
        clock.advance(TTL);
        let mut next = Journal::acquire(h.clone(), "demo", "next", TTL).await?;
        push_over(&mut next, &r, &a).await?;
        next.finish(&r.remote).await?;
        held.open();
        Ok::<_, anyhow::Error>(next)
    });
    let next = next?;
    assert!(late.is_err());
    assert_eq!(h.doc_get(&key).await?.unwrap().value["ended"], true);
    let after = next.dropped_at(a.pr, a.task(), &a.head, evt.created);
    assert_eq!(after.await?, None);
    Ok(())
}

/// hgl-ai#5255: a holder stops after it stated the landing, while it reads the fences. The next
/// one finishes, takes a new ask for the head, and an operator drops that.
#[tokio::test]
async fn a_late_finish_of_a_former_holder_ends_no_later_drop() -> Result<()> {
    let (hub, clock) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (msg, _, _) = dispatch_inputs(&r, &hub).await?;
    let h = Arc::new(hub.connect("lander"));
    let mut first = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    first.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let a = first.queue().asks()[0].clone();
    let item = json!({"repo":a.repo,"pr":a.pr,"head":a.head,"id":a.request,"at":a.revision});
    let evt = h.stream_state("evt.>").await?;
    let dropped = first.drop_ask("drop-1", &item, &evt, &|| Ok(())).await?;
    assert!(dropped.is_some());
    push_over(&mut first, &r, &a).await?;
    // It is read before the other one.
    let other = "0".repeat(40);
    let earlier = format!("doc.lander.fence.demo.{}.1.{other}", a.pr);
    let fence = json!({"pr":a.pr,"task":1,"head":other,"after":1});
    h.doc_create(&earlier, fence).await?;
    let held = hub.gate(&format!("get:{earlier}"));
    let (late, next) = tokio::join!(first.finish(&r.remote), async {
        held.reached().await;
        clock.advance(TTL);
        let mut next = Journal::acquire(h.clone(), "demo", "next", TTL).await?;
        next.finish(&r.remote).await?;
        let mut again = msg.clone();
        again.env.id = "land-again".into();
        again.place.seq += 1;
        next.enqueue(&again, Time::UNIX_EPOCH).await?;
        let b = next.queue().asks()[0].clone();
        let item = json!({"repo":b.repo,"pr":b.pr,"head":b.head,"id":b.request,"at":b.revision});
        let evt = h.stream_state("evt.>").await?;
        let dropped = next.drop_ask("drop-2", &item, &evt, &|| Ok(())).await?;
        assert!(dropped.is_some());
        // The next save moves the fence to its document.
        let mut more = again.clone();
        more.env.id = "land-more".into();
        more.place.seq += 1;
        next.enqueue(&more, Time::UNIX_EPOCH).await?;
        held.open();
        Ok::<_, anyhow::Error>((next, evt))
    });
    let (next, evt) = next?;
    assert!(late.is_err());
    let after = next.dropped_at(a.pr, a.task(), &a.head, evt.created);
    assert_eq!(after.await?, Some(evt.last));
    Ok(())
}

/// hgl-ai#5255: EVT has not moved between the drop that a landing ended and the next drop.
#[tokio::test]
async fn a_drop_after_a_landing_holds_though_evt_stands_still() -> Result<()> {
    let (hub, _) = MemoryHub::scripted();
    let r = Rig::new().await?;
    let (mut msg, _, _) = dispatch_inputs(&r, &hub).await?;
    let h = Arc::new(hub.connect("lander"));
    let mut journal = Journal::acquire(h.clone(), "demo", "first", TTL).await?;
    let evt = h.stream_state("evt.>").await?;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let a = journal.queue().asks()[0].clone();
    let item = json!({"repo":a.repo,"pr":a.pr,"head":a.head,"id":a.request,"at":a.revision});
    let dropped = journal.drop_ask("drop-1", &item, &evt, &|| Ok(())).await?;
    assert!(dropped.is_some());
    push_over(&mut journal, &r, &a).await?;
    journal.finish(&r.remote).await?;
    let ended = journal.dropped_at(a.pr, a.task(), &a.head, evt.created);
    assert_eq!(ended.await?, None);

    msg.env.id = "land-again".into();
    msg.place.seq += 1;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let b = journal.queue().asks()[0].clone();
    let item = json!({"repo":b.repo,"pr":b.pr,"head":b.head,"id":b.request,"at":b.revision});
    let dropped = journal.drop_ask("drop-2", &item, &evt, &|| Ok(())).await?;
    assert!(dropped.is_some());
    // The next save moves the fence to its document.
    msg.env.id = "land-more".into();
    msg.place.seq += 1;
    journal.enqueue(&msg, Time::UNIX_EPOCH).await?;
    let key = format!("doc.lander.fence.demo.{}.{}.{}", a.pr, a.task(), a.head);
    assert_eq!(h.doc_get(&key).await?.unwrap().value.get("ended"), None);
    let after = journal.dropped_at(a.pr, a.task(), &a.head, evt.created);
    assert_eq!(after.await?, Some(evt.last));
    Ok(())
}
