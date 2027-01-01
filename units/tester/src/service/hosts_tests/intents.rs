use super::*;

const REQUEST: &str = "doc.tester.request.";

async fn intent(h: &Bus, suffix: &str) -> String {
    let name = format!("{REQUEST}{suffix}");
    h.doc_create(&format!("{name}.intent.0.test-a"), true.into())
        .await
        .unwrap();
    name
}

async fn bind(two: &Two, h: &Bus, name: &str, id: &str) {
    let old = two.example("doc.tester.run.v1", "ready-from-built.json");
    let run = plan::repeat(h.as_ref(), "test-a", id, &old);
    h.doc_create(name, json!({"id":id,"submission":run}))
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn late_bindings_pass_a_held_historical_read_and_a_held_queue_reply() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let cut = crate::cut::Cut::new(h.clone());
    let bus: Bus = cut.clone();
    let first = intent(&h, "first").await;
    let second = intent(&h, "second").await;
    let history = format!("{REQUEST}z-history");
    h.doc_create(&history, json!({"expired":true}))
        .await
        .unwrap();
    let held = two.p.hub.gate(&format!("get:{history}"));
    let reply = cut.hold_create_reply(&key(OLD));
    let other = "20261218-172241-4b5c6d";
    let mut one = h.doc_watch(&key(OLD)).await.unwrap();
    let mut two_runs = h.doc_watch(&key(other)).await.unwrap();
    let scan = t.jobs.restore_requests(&bus, Arc::default());
    tokio::pin!(scan);
    assert!(futures::poll!(&mut scan).is_pending());
    held.reached().await;
    bind(&two, &h, &first, OLD).await;
    assert_eq!(one.next().await.unwrap().unwrap().value["id"], OLD);
    bind(&two, &h, &second, other).await;
    assert_eq!(two_runs.next().await.unwrap().unwrap().value["id"], other);
    reply.send(()).unwrap();
    held.open();
    scan.await;
    t.jobs.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn direct_recovery_rotates_past_a_full_batch_of_held_reads() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let cut = crate::cut::Cut::new(h.clone());
    cut.deny_watches(REQUEST);
    let bus: Bus = cut;
    let mut early = Vec::new();
    for n in 0..request::MAX_READS {
        early.push(intent(&h, &format!("early-{n:02}")).await);
    }
    let tail = intent(&h, "tail").await;
    t.jobs.restore_requests(&bus, Arc::default()).await;
    let gates: Vec<_> = early
        .iter()
        .map(|k| two.p.hub.gate(&format!("get:{k}")))
        .collect();
    two.p.clock.advance(chrono::Duration::seconds(1));
    for gate in &gates {
        gate.reached().await;
    }
    let mut runs = h.doc_watch(&key(OLD)).await.unwrap();
    bind(&two, &h, &tail, OLD).await;
    let again = two.p.hub.gate(&format!("get:{}", early[0]));
    let last = two.p.hub.gate(&format!("get:{tail}"));
    two.p.clock.advance(chrono::Duration::seconds(2));
    tokio::select! {
        biased;
        _ = last.reached() => last.open(),
        _ = again.reached() => panic!("restarted at the blocked first batch"),
    }
    assert_eq!(runs.next().await.unwrap().unwrap().value["id"], OLD);
    t.jobs.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn an_index_read_uses_the_shared_binding_permit() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let name = intent(&h, "slow").await;
    let gate = two.p.hub.gate(&format!("get:{name}.intent.0.test-a"));
    let scan = t.jobs.restore_requests(&h, Arc::default());
    tokio::pin!(scan);
    assert!(futures::poll!(&mut scan).is_pending());
    gate.reached().await;
    assert_eq!(
        t.jobs.binding_reads.available_permits(),
        request::MAX_READS - 1
    );
    gate.open();
    scan.await;
    t.jobs.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn an_early_watch_event_survives_a_later_failed_discovery_read() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let cut = crate::cut::Cut::new(h.clone());
    let bus: Bus = cut.clone();
    let first = intent(&h, "a-first").await;
    let mut held = Vec::new();
    for n in 0..request::MAX_READS {
        let name = format!("{REQUEST}history-{n}");
        h.doc_create(&name, json!({"expired":true})).await.unwrap();
        held.push(two.p.hub.gate(&format!("get:{name}")));
    }
    let last = intent(&h, "z-last").await;
    let scan = t.jobs.restore_requests(&bus, Arc::default());
    tokio::pin!(scan);
    assert!(futures::poll!(&mut scan).is_pending());
    for gate in &held {
        gate.reached().await;
    }

    // The first run proves the watch has consumed the earlier write
    // for the key that has yet to get a discovery slot.
    let other = "20261218-172241-4b5c6d";
    let mut seen = h.doc_watch(&key(OLD)).await.unwrap();
    bind(&two, &h, &last, other).await;
    bind(&two, &h, &first, OLD).await;
    assert_eq!(seen.next().await.unwrap().unwrap().value["id"], OLD);
    cut.fail_next_read(&last);
    for gate in held {
        gate.open();
    }
    scan.await;
    cut.read_failed.notified().await;
    let mut queued = h.doc_watch(&key(other)).await.unwrap();
    two.p.clock.advance(chrono::Duration::seconds(1));
    assert_eq!(queued.next().await.unwrap().unwrap().value["id"], other);
    t.jobs.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_middle_read_gets_the_first_permit_next_window() {
    let mut two = Two::new();
    let (h, t) = two.tester("test-a", linux(), &[]);
    let cut = crate::cut::Cut::new(h.clone());
    cut.deny_watches(REQUEST);
    let bus: Bus = cut;
    intent(&h, "a").await;
    let middle = intent(&h, "b").await;
    let tail = intent(&h, "c").await;
    t.jobs.restore_requests(&bus, Arc::default()).await;
    let _other_reads = t
        .jobs
        .binding_reads
        .acquire_many((request::MAX_READS - 1) as u32)
        .await
        .unwrap();
    let hold = two.p.hub.gate(&format!("get:{middle}"));
    two.p.clock.advance(chrono::Duration::seconds(1));
    hold.reached().await;
    let mut queued = h.doc_watch(&key(OLD)).await.unwrap();
    bind(&two, &h, &middle, OLD).await;
    let retry = two.p.hub.gate(&format!("get:{middle}"));
    let later = two.p.hub.gate(&format!("get:{tail}"));
    two.p.clock.advance(chrono::Duration::seconds(2));
    tokio::select! {
        _ = retry.reached() => retry.open(),
        _ = later.reached() => panic!("skipped the cancelled read"),
    }
    assert_eq!(queued.next().await.unwrap().unwrap().value["id"], OLD);
    t.jobs.shutdown().await;
}
