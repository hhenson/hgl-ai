use super::*;
use crate::lane::scripted::MAIN;

fn gate(site: &Site, id: &str, unit: &str) -> Value {
    let mut ask = site.ask(id)["asked"].take();
    ask["request"]["env"]["about"] = json!({"repo":"hgl-ai","issue":12});
    let b = &mut ask["request"]["body"];
    b["purpose"] = "gate".into();
    b["unit"] = unit.into();
    b["base"] = MAIN.into();
    site.worker.initial(site.h.as_ref(), id, ask)
}

async fn kit() -> Site {
    let site = Site::with("[[step]]\nname='lint'\nrun='true'\n", |r| r.concurrency = 3).await;
    site.script
        .kit
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let second = site.root.path().join("task/src/units/second");
    fs::create_dir_all(&second).unwrap();
    fs::write(second.join("tests.toml"), "").unwrap();
    site
}

#[tokio::test(start_paused = true)]
async fn kit_units_read_one_checkout_and_the_last_returns_it() {
    let site = kit().await;
    let (started, mut steps) = tokio::sync::mpsc::unbounded_channel();
    site.run(move |ws, _, _, _| {
        let (go, resume) = oneshot::channel();
        started.send((ws.clone(), go)).unwrap();
        let _ = futures::executor::block_on(resume);
        Script::pass()
    });
    let (made, making) = oneshot::channel();
    let (go, resume) = mpsc::channel();
    *site.script.make.lock().unwrap() = Some(Box::new(move || {
        made.send(()).unwrap();
        let _ = resume.recv();
    }));
    let submit = async |id, unit| {
        site.worker
            .submit(site.h.clone(), gate(&site, id, unit))
            .await
            .unwrap();
    };
    submit(FIRST, "demo").await;
    tokio::select! {
        result = making => result.unwrap(),
        row = site.ended(FIRST) => panic!("failed before make: {row}"),
    }
    let rows = site.h.doc_watch(&key(SECOND)).await.unwrap();
    submit(SECOND, "second").await;
    let queued = rows
        .filter(|row| std::future::ready(!row.as_ref().unwrap().value["reason"].is_null()))
        .next()
        .await
        .unwrap()
        .unwrap()
        .value;
    assert_eq!(queued["status"], "queued");
    assert_eq!(
        queued["reason"],
        format!("waits for the checkout of {FIRST}")
    );
    assert_eq!(site.worker.slots.available_permits(), 2);
    go.send(()).unwrap();
    let mut running = BTreeMap::new();
    for _ in 0..2 {
        tokio::select! {
            Some((ws, resume)) = steps.recv() => {
                running.insert(ws.tmp.split('/').next_back().unwrap().to_owned(), (ws, resume));
            }
            row = site.ended(FIRST) => panic!("first ended before overlap: {row}"),
            row = site.ended(SECOND) => panic!("second ended before overlap: {row}"),
        }
    }
    let (one, finish_one) = running.remove(FIRST).unwrap();
    let (two, finish_two) = running.remove(SECOND).unwrap();
    assert_eq!(one.src, two.src);
    assert_ne!(one.tmp, two.tmp);
    assert!(!Path::new(&two.build).starts_with(&one.build));
    assert_eq!(site.worker.slots.available_permits(), 1);

    // Neither another merge nor a later life may borrow this checkout.
    for change in ["head", "base", "life", "tree"] {
        let mut r = gate(&site, THIRD, "demo");
        match change {
            "life" => r["asked"]["request"]["body"]["life"] = 2.into(),
            "tree" => r["asked"]["request"]["body"]["tree"] = "other".into(),
            _ => r[change] = "ffffffffffffffffffffffffffffffffffffffff".into(),
        }
        let end = Cancel::default();
        let both = site
            .worker
            .slots
            .again(site.worker.slots.number(), Turn::Gate, &r, &end);
        assert!(both.now_or_never().is_none(), "{change}");
    }
    finish_one.send(()).unwrap();
    let done = site.ended(FIRST).await;
    assert_eq!(done["status"], "pass", "{done}");
    assert_eq!(done["taking_tree"], true);
    assert!(!site.worker.free_owned(site.h.as_ref(), FIRST).await.unwrap());
    assert!(site.script.tree.lock().unwrap().events.is_empty());
    finish_two.send(()).unwrap();
    let done = site.ended(SECOND).await;
    assert_eq!(done["status"], "pass", "{done}");
    site.worker.drained().await;
    assert!(site.worker.reserved.lock().unwrap().is_empty());
    site.worker.free_kept(site.h.as_ref(), None).await;
    assert!(site.saved(FIRST).await["taking_tree"].is_null());
    let events = &site.script.tree.lock().unwrap().events;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["user"]["build"], FIRST);
    assert_eq!(site.worker.slots.available_permits(), 3);
}

async fn first_running(site: &Site) -> oneshot::Sender<()> {
    let (started, finish) = site.hold_step();
    site.worker
        .submit(site.h.clone(), gate(site, FIRST, "demo"))
        .await
        .unwrap();
    tokio::select! {
        result = started => result.unwrap(),
        row = site.ended(FIRST) => panic!("first never ran: {row}"),
    }
    finish
}

#[tokio::test(start_paused = true)]
async fn the_last_release_can_win_the_race_with_an_incoming_reader() {
    let site = kit().await;
    let finish = first_running(&site).await;
    site.h
        .doc_create(&key(SECOND), gate(&site, SECOND, "second"))
        .await
        .unwrap();
    let claiming = site.memory.gate(&format!("wrote:{}", key(SECOND)));
    site.worker.dispatch(site.h.clone(), SECOND.into());
    claiming.reached().await;
    assert_eq!(site.saved(SECOND).await["status"], "running");
    finish.send(()).unwrap();
    assert_eq!(site.ended(FIRST).await["status"], "pass");
    site.script.freed.notified().await;
    claiming.open();
    let row = site.ended(SECOND).await;
    assert_eq!(row["status"], "pass", "{row}");
    site.worker.drained().await;
    let users: Vec<_> = site
        .script
        .tree
        .lock()
        .unwrap()
        .events
        .iter()
        .map(|e| e["user"]["build"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(users, [FIRST, SECOND]);
}

#[tokio::test(start_paused = true)]
async fn an_expired_owner_cannot_return_the_checkout_under_a_reader() {
    let site = kit().await;
    let _held = first_running(&site).await;
    site.clock.advance(chrono::Duration::minutes(5));
    let (began, packing) = oneshot::channel();
    let (go, resume) = mpsc::channel::<()>();
    *site.script.pack.lock().unwrap() = Some(Box::new(move || {
        let _ = began.send(());
        let _ = resume.recv();
    }));
    site.worker
        .submit(site.h.clone(), gate(&site, SECOND, "second"))
        .await
        .unwrap();
    tokio::select! {
        result = packing => result.unwrap(),
        row = site.ended(SECOND) => panic!("reader never packed: {row}"),
    }
    site.clock.advance(chrono::Duration::minutes(10));
    let row = site.ended(FIRST).await;
    assert_eq!(row["status"], "not-run", "{row}");
    site.worker.slots.writer_done(FIRST).await;
    assert!(!site.worker.free_owned(site.h.as_ref(), FIRST).await.unwrap());
    assert_eq!(site.script.tree.lock().unwrap().events, [json!("exited")]);
    drop(go);
    let row = site.ended(SECOND).await;
    assert_eq!(row["status"], "pass", "{row}");
    site.worker.drained().await;
    let events = &site.script.tree.lock().unwrap().events;
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[1]["user"]["build"], FIRST);
}
