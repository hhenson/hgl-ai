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
    assert_eq!(result.unwrap().value.unwrap()["id"], FIRST);
    assert!(site.worker.active.lock().unwrap().contains_key(FIRST));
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
    let rows = rows.iter().collect::<Vec<_>>();
    landing::ID_VISITS.set(0);
    assert!(
        site.worker
            .replaced_among(site.h.as_ref(), rows[0], &rows)
            .await
            .unwrap()
            .is_none()
    );
    assert!(landing::ID_VISITS.get() <= rows.len());
}

#[tokio::test(start_paused = true)]
async fn recovery_removes_abandoned_staging_but_spares_a_live_pack() {
    let site = Site::new("").await;
    let root = site.worker.lane.cfg.root.join("artifacts");
    let stage = root.join(format!(".pack-{FIRST}-partial"));
    let published = root.join(FIRST);
    fs::create_dir_all(&stage).unwrap();
    fs::create_dir_all(&published).unwrap();
    fs::write(stage.join("partial"), b"incomplete").unwrap();
    let mut dir = Some(fs::File::open(&stage).unwrap());
    let writer = crate::lock::FileLock::try_file(&mut dir).unwrap().unwrap();
    site.worker.settle_runs(site.h.clone()).await.unwrap();
    assert!(stage.join("partial").exists());
    drop(writer);
    site.worker.settle_runs(site.h.clone()).await.unwrap();
    assert!(!stage.exists());
    assert!(published.exists());
}
