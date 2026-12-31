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
