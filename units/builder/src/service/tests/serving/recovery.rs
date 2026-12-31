//! Submission, recovery and release work on the scripted hub.
use super::*;

#[tokio::test(start_paused = true)]
async fn iterate_resolves_a_lost_create_before_answering() {
    let site = Site::new("").await;
    let mut row = site.ask(FIRST);
    row["purpose"] = "iterate".into();
    row["asked"]["request"]["body"]["purpose"] = "iterate".into();
    let h = Faulty::at(&site.h, "create", &key(FIRST), Fault::Lost, 1);
    let result = site.worker.submit(h, row.clone()).await;
    assert_eq!(site.saved(FIRST).await["asked"], row["asked"]);
    let reply = result.unwrap();
    assert!(!reply.repeated);
    assert_eq!(reply.value.unwrap()["id"], FIRST);
    assert!(
        site.worker
            .submit(site.h.clone(), row)
            .await
            .unwrap()
            .repeated
    );
    assert!(site.worker.active.lock().unwrap().contains_key(FIRST));
    site.worker.quiesce();
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn lost_create_and_readback_still_answer_the_first_delivery() {
    let site = Site::new("").await;
    let h = Faulty::at(&site.h, "create", &key(FIRST), Fault::Lost, 1);
    let h = Faulty::at(&h, "get", &key(FIRST), Fault::Away, 1);
    let mut submit = Box::pin(site.worker.submit(h, site.ask(FIRST)));
    assert!(submit.as_mut().now_or_never().is_none());
    assert_eq!(site.saved(FIRST).await["status"], "queued");
    site.clock.advance(
        chrono::Duration::from_std(site.worker.lane.cfg.waits.get().result_retry).unwrap(),
    );
    assert!(!submit.await.unwrap().repeated);
    site.worker.quiesce();
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn a_queued_build_survives_a_failed_id_check() {
    let mut site = Site::new("").await;
    let h = Faulty::at(
        &site.h,
        "get",
        &format!("doc.builder.reserved.{FIRST}"),
        Fault::Away,
        1,
    );
    let submit = site.worker.submit(h, site.ask(FIRST));
    tokio::pin!(submit);
    let reply = tokio::select! {
        reply = &mut submit => reply,
        Some(wait) = site.armed.recv() => {
            assert_eq!(site.saved(FIRST).await["status"], "queued");
            site.clock.advance(wait);
            submit.await
        }
    };
    assert_eq!(reply.unwrap().value.unwrap()["id"], FIRST);
    assert!(site.worker.active.lock().unwrap().contains_key(FIRST));
    site.worker.quiesce();
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn fresh_marked_after_takeover_reaches_the_new_owner() {
    for collision in [false, true] {
        let site = Site::new("").await;
        let first = site.worker.start(site.h.clone()).await.unwrap();
        let mut old = site.ask(FIRST);
        old["status"] = "fail".into();
        old["published"] = true.into();
        site.h.doc_create(&key(FIRST), old.clone()).await.unwrap();
        let root = tempfile::tempdir().unwrap();
        let next = worker(root.path()).await;
        let _slot = next.slots.acquire().await.unwrap();
        let mark = site.memory.gate(&format!("put:{}", key(FIRST)));
        let ask = message(&json!({"way":"fresh","item":{"id":FIRST},"reason":"retry"}));
        let by = next_id(&ask, "fresh");
        let takeover = async {
            mark.reached().await;
            let ownership = next.start(site.h.clone()).await.unwrap();
            assert_eq!(
                first.await.unwrap().unwrap_err().to_string(),
                "successor took over"
            );
            assert!(site.saved(FIRST).await["replaced"].is_null());
            if collision {
                site.h
                    .doc_create(&key(&by), record(&by, "pass"))
                    .await
                    .unwrap();
            }
            mark.open();
            ownership.abort_handle()
        };
        let fresh = site.worker.again(site.h.clone(), &ask, &old, "fresh");
        let (reply, stop_owner) = tokio::join!(fresh, takeover);
        let answer = reply.unwrap().value.unwrap();
        let id = field(&answer, "id").unwrap();
        assert_eq!(id != by, collision);
        assert_eq!(site.saved(FIRST).await["replaced"]["by"], id);
        assert_eq!(site.saved(id).await["replaces"], FIRST);
        assert!(site.worker.active.lock().unwrap().is_empty());
        let owner = next.generation.load(std::sync::atomic::Ordering::SeqCst);
        let changes = site.h.doc_watch(&key(id)).await.unwrap();
        assert!(
            changes
                .any(|doc| std::future::ready(doc.unwrap().value["owner"] == owner))
                .await
        );
        assert!(next.active.lock().unwrap().contains_key(id));
        stop_owner.abort();
    }
}

#[tokio::test(start_paused = true)]
async fn a_withdrawn_conflict_follows_the_other_owners_renumber() {
    let site = Site::new("").await;
    let root = tempfile::tempdir().unwrap();
    let recovering = worker(root.path()).await;
    let _slot = recovering.slots.acquire().await.unwrap();
    let mut old = record(FIRST, "pass");
    let mut next = site.ask(SECOND);
    next["replaces"] = FIRST.into();
    old["replaced"] = json!({"by":SECOND,"override":"fresh"});
    old["replacement"] = next.clone();
    site.h.doc_create(&key(FIRST), old).await.unwrap();
    let held = format!("doc.builder.reserved.{SECOND}");
    site.h
        .doc_create(&held, json!({"held":true,"for":{"ask":"other"}}))
        .await
        .unwrap();
    let check = site.memory.gate(&format!("get:{held}"));
    let recovery = recovering.submit_replacement(&site.h, FIRST, next.clone());
    tokio::pin!(recovery);
    tokio::select! {
        _ = check.reached() => {}
        result = &mut recovery => panic!("missed reservation: {result:?}"),
    }
    let (relay, read, resume) = Faulty::before_get(&site.h, key(SECOND));
    let former = site.worker.submit_replacement(&relay, FIRST, next);
    tokio::pin!(former);
    tokio::select! {
        result = read => result.unwrap(),
        result = &mut former => panic!("missed conflict: {result:?}"),
    }
    check.open();
    let answer = recovery.await.unwrap().value.unwrap();
    assert_ne!(answer["id"], SECOND);
    assert!(site.h.doc_get(&key(SECOND)).await.unwrap().is_none());
    site.worker.quiesce();
    resume.send(()).unwrap();
    assert_eq!(former.await.unwrap().value.unwrap(), answer);
    recovering.quiesce();
    recovering.drained().await;
}

#[tokio::test(start_paused = true)]
async fn fresh_resumes_the_saved_link_after_a_lost_renumber_reply() {
    let mut site = Site::new("").await;
    let mut old = record(FIRST, "pass");
    let mut next = site.ask(SECOND);
    next["replaces"] = FIRST.into();
    old["replaced"] = json!({"by":SECOND,"override":"fresh"});
    old["replacement"] = next.clone();
    site.h.doc_create(&key(FIRST), old).await.unwrap();
    site.h
        .doc_create(&key(SECOND), record(SECOND, "pass"))
        .await
        .unwrap();
    let h = Faulty::at(&site.h, "put", &key(FIRST), Fault::Lost, 1);
    let submit = site.worker.submit_replacement(&h, FIRST, next);
    tokio::pin!(submit);
    let reply = tokio::select! {
        reply = &mut submit => reply,
        Some(wait) = site.armed.recv() => {
            site.clock.advance(wait);
            submit.await
        }
    };
    let saved = site.saved(FIRST).await;
    let by = field(&saved["replaced"], "by").unwrap();
    assert_ne!(by, SECOND);
    assert_eq!(reply.unwrap().value.unwrap()["id"], by);
    assert_eq!(site.saved(by).await["replaces"], FIRST);
    assert!(site.worker.active.lock().unwrap().contains_key(by));
    site.worker.quiesce();
    site.worker.drained().await;
}

#[tokio::test(start_paused = true)]
async fn cleanup_skips_settled_rows_and_rechecks_reopened_ends() {
    let site = Site::new("").await;
    let name = landing::landing(site.h.as_ref(), "demo", 12);
    let rev = site
        .h
        .doc_create(&name, json!({"done":true}))
        .await
        .unwrap();
    let reads = Arc::new(Mutex::new(0));
    let count = reads.clone();
    let target = name.clone();
    let h = Faulty::picked(&site.h, move |call, key, _| {
        if call == "get" && key == target {
            *count.lock().unwrap() += 1;
        }
        Fault::No
    });
    site.worker.resume_landings(h.as_ref()).await.unwrap();
    assert_eq!(*reads.lock().unwrap(), 0);
    site.h
        .doc_update(&name, json!({"ended":true,"issue":12,"repo":"demo"}), rev)
        .await
        .unwrap();
    site.worker.resume_landings(h.as_ref()).await.unwrap();
    assert!(*reads.lock().unwrap() > 0);
}

#[tokio::test(start_paused = true)]
async fn pruning_refreshes_one_hold_and_sees_new_alias_pins() {
    let site = Site::new("").await;
    let mut alias = record(SECOND, "pass");
    alias["proof"] = "compiled".into();
    alias["reused"] = json!({"from":FIRST});
    site.h.doc_create(&key(SECOND), alias).await.unwrap();
    let opens = Arc::new(Mutex::new(0));
    let count = opens.clone();
    let h = Faulty::picked(&site.h, move |call, key, _| {
        if call == "hold" && key == "doc.tester.run." {
            *count.lock().unwrap() += 1;
        }
        Fault::No
    });
    assert!(!site.worker.protected(h.as_ref(), FIRST).await.unwrap());
    site.memory
        .rights(&json!({"unit":"tester","identity":"tester"}));
    let tester = site.memory.connect("tester");
    let name = format!("doc.tester.run.{THIRD}");
    let rev = tester
        .doc_create(&name, json!({"status":"queued","for":SECOND}))
        .await
        .unwrap();
    assert!(site.worker.protected(h.as_ref(), FIRST).await.unwrap());
    tester
        .doc_update(&name, json!({"status":"pass","for":SECOND}), rev)
        .await
        .unwrap();
    assert!(!site.worker.protected(h.as_ref(), FIRST).await.unwrap());
    assert_eq!(*opens.lock().unwrap(), 1);
}

#[tokio::test(start_paused = true)]
async fn release_checks_do_not_rescan_history_for_each_unmarked_build() {
    let site = Site::new("").await;
    let rows = [FIRST, SECOND, THIRD].map(|id| record(id, "pass"));
    let visits = std::cell::Cell::new(0);
    let history = rows.iter().inspect(|_| visits.set(visits.get() + 1));
    assert!(
        site.worker
            .replaced_among(site.h.as_ref(), &rows[0], history)
            .await
            .unwrap()
            .is_none()
    );
    // At most one pass for the index and one for the local builds.
    assert!((rows.len()..=2 * rows.len()).contains(&visits.get()));
}

#[tokio::test(start_paused = true)]
async fn an_unlocked_stage_waits_for_its_resource_command() {
    let site = Site::new("").await;
    let root = site.worker.lane.cfg.root.join("artifacts");
    fs::create_dir_all(&root).unwrap();
    let stage = crate::pack::stage(&root, FIRST).unwrap().0.keep();
    let other = crate::pack::stage(&root, SECOND).unwrap().0.keep();
    let build = stage.join("producer/build");
    fs::create_dir_all(&build).unwrap();
    let writable = build.canonicalize().unwrap().to_str().unwrap().to_owned();
    let (next, nonce) = successor_with_record(&site, "resource", writable).await;
    next.settle_runs(site.h.clone()).await.unwrap();
    assert!(build.exists());
    assert!(!other.exists());
    next.lane.exec.set_aside(&nonce).unwrap();
    next.settle_runs(site.h.clone()).await.unwrap();
    assert!(!stage.exists());
}

#[tokio::test(start_paused = true)]
async fn recovery_removes_abandoned_staging_but_spares_a_live_pack() {
    use std::os::unix::fs::PermissionsExt;

    let site = Site::new("").await;
    let root = site.worker.lane.cfg.root.join("artifacts");
    let published = root.join(FIRST);
    fs::create_dir_all(&published).unwrap();
    let unrelated = root.join(".pack-unrelated");
    fs::create_dir(&unrelated).unwrap();
    let (dir, writer) = crate::pack::stage(&root, FIRST).unwrap();
    let stage = dir.keep();
    let producer = stage.join("producer");
    fs::create_dir(&producer).unwrap();
    fs::write(producer.join("partial"), b"incomplete").unwrap();
    fs::set_permissions(&producer, fs::Permissions::from_mode(0o555)).unwrap();
    site.worker.settle_runs(site.h.clone()).await.unwrap();
    assert!(producer.join("partial").exists());
    drop(writer);
    site.worker.settle_runs(site.h.clone()).await.unwrap();
    assert!(!stage.exists());
    assert!(published.exists());
    assert!(unrelated.exists());
}
