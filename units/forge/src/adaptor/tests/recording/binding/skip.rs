pub(in super::super) mod fault;
pub(in super::super) mod stall;
mod tasks;
use super::recovery::two_repos;
use super::*;
use futures::{FutureExt, StreamExt};
use hgl_ai_kit::{Answer, Running};

async fn serve(ingress: &Arc<Ingress>) -> Running {
    serve_with(ingress, ingress.hub.clone()).await
}

async fn serve_with(ingress: &Arc<Ingress>, hub: Arc<dyn Hub>) -> Running {
    let now = hub.clock().now();
    Service::new(ROLE, "test", hub)
        .boot(now, None)
        .started(now)
        .consume(&[ready::SUBJECT])
        .start(read::Reader(ingress.clone()))
        .await
        .unwrap()
}

async fn ask(bus: &MemoryHub, way: &str) -> Value {
    let operator = bus.connect("operator");
    let until = operator.clock().now() + chrono::Duration::minutes(5);
    let request = if way == "health" {
        Draft::new("req.forge.health", json!({}))
    } else {
        Draft::new(
            "req.forge.override",
            json!({"way":way,"item":{"id":"blocked"},"reason":"repair Ready"}),
        )
    };
    let Answer::Reply(reply) = operator.request(request, until).await.unwrap() else {
        panic!("missing {way} reply")
    };
    reply.body
}

#[tokio::test(start_paused = true)]
async fn refused_ready_survives_a_failed_fifo_advance_and_restart() {
    let (bus, _) = MemoryHub::scripted();
    setup(&bus);
    let state = Arc::new(StdMutex::new(Forge {
        rejected: Some(Ok(Reply::new(429, ""))),
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    let hub = ingress.hub.clone();
    let cursor = format!("doc.forge.retry.{}", crate::fact::digest(&("demo", 12)));
    // Use an existing cursor so the update gate observes even a failed write.
    hub.doc_create(&cursor, json!(0)).await.unwrap();
    let mut running = serve(&ingress).await;
    send(&bus, "first").await;
    let status = running
        .wait(|s| !s.handled.is_empty() || s.stuck.is_some())
        .await;
    assert!(status.stuck.is_none(), "{status:?}");
    assert_eq!(status.handled[0].2, Handled::Done);
    running.stop().await.unwrap();
    assert_eq!(state.lock().unwrap().posts, 1);

    state.lock().unwrap().rejected = Some(Ok(Reply::new(422, "")));
    bus.cut(&cursor, 0);
    let failed = bus.gate(&format!("wrote:{cursor}"));
    let workers = ready::workers(&ingress);
    failed.reached().await;
    drop(workers);
    assert_eq!(hub.doc_get(&cursor).await.unwrap().unwrap().value, 0);
    assert_eq!(state.lock().unwrap().posts, 2);
    assert_eq!(super::refused::events(&bus).len(), 1);

    let restarted = start(&bus, &state);
    let advanced = bus.gate(&format!("wrote:{cursor}"));
    let workers = ready::workers(&restarted);
    advanced.reached().await;
    assert_eq!(hub.doc_get(&cursor).await.unwrap().unwrap().value, 1);
    assert_eq!(state.lock().unwrap().posts, 2);
    assert!(!bus.stored().iter().any(|m| m.subject == "evt.forge.pr"));
    assert_eq!(super::refused::events(&bus).len(), 1);
    advanced.open();
    let fresh = ready_note(&restarted);
    assert_eq!(
        ready::handle(&restarted, restarted.hub.as_ref(), &fresh).await,
        Handled::Done
    );
    assert_eq!(state.lock().unwrap().posts, 3);
    assert_eq!(state.lock().unwrap().pulls[1]["number"], 40);
    let first = hub.fetch("first").await.unwrap().unwrap();
    assert!(matches!(
        apply(&restarted, &first).await,
        Handled::Refused(_)
    ));
    drop(workers);
}

#[tokio::test(start_paused = true)]
async fn persistent_write_failure_can_be_skipped_and_unskip_must_actually_publish() {
    let (bus, _) = MemoryHub::scripted();
    setup(&bus);
    let state = Arc::new(StdMutex::new(Forge {
        delay_commit: true,
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    let hub = ingress.hub.clone();
    let mut running = serve(&ingress).await;
    for id in ["blocked", "behind"] {
        send(&bus, id).await;
    }
    let status = running
        .wait(|s| s.handled.len() == 2 || s.stuck.is_some())
        .await;
    assert!(status.stuck.is_none());
    let mut held = hub.doc_watch("doc.forge.stuck.blocked").await.unwrap();
    let workers = ready::workers(&ingress);
    assert_eq!(held.next().await.unwrap().unwrap().value["hold"], "stuck");
    let health = ask(&bus, "health").await;
    assert!(
        health["value"]["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["level"] == "fail" && c["detail"].as_str().unwrap().contains("blocked")),
        "{health}"
    );
    let mut behind = hub.doc_watch("doc.forge.stuck.behind").await.unwrap();
    let skip = ask(&bus, "skip").await;
    assert_eq!(skip["state"], "done", "{skip}");
    assert_eq!(behind.next().await.unwrap().unwrap().value["hold"], "stuck");
    let aside = "doc.forge.aside.blocked";
    let saved = hub.doc_get(aside).await.unwrap().unwrap().value;
    assert_eq!(saved["message"]["body"]["text"], "blocked");
    assert_eq!(saved["place"]["stream"], "EVT");
    running.stop().await.unwrap();
    drop(workers);

    let restarted = start(&bus, &state);
    let running = serve(&restarted).await;
    let before = hub.doc_keys("doc.forge.retry.").await.unwrap();
    let failed = ask(&bus, "unskip").await;
    assert_eq!(failed["state"], "refused", "{failed}");
    assert_ne!(
        hub.doc_get(aside).await.unwrap().unwrap().value["unskip"]["given"],
        true
    );
    assert_eq!(hub.doc_keys("doc.forge.retry.").await.unwrap(), before);
    assert!(!bus.stored().iter().any(|m| m.subject == "evt.forge.pr"));

    // The first create finally commits. Resume the later Ready and
    // separately give the saved original under the kit's unskip lease.
    {
        let mut f = state.lock().unwrap();
        let pull = f.in_flight.take().unwrap();
        f.pulls.push(pull);
    }
    let cursor = format!("doc.forge.retry.{}", crate::fact::digest(&("demo", 12)));
    let advanced = bus.gate(&format!("wrote:{cursor}"));
    let workers = ready::workers(&restarted);
    advanced.reached().await;
    advanced.open();
    // Losing the first publish after the commit must not turn a
    // recoverable unskip into a permanent refusal.
    bus.cut("evt.forge.pr", 0);
    let done = ask(&bus, "unskip").await;
    assert_eq!(done["state"], "done", "{done}");
    assert_eq!(
        hub.doc_get(aside).await.unwrap().unwrap().value["unskip"]["given"],
        true
    );
    assert_eq!(state.lock().unwrap().posts, 1);
    assert_eq!(
        bus.stored()
            .into_iter()
            .filter(|m| m.subject == "evt.forge.pr" && m.decode().unwrap().body["whole"] == true)
            .count(),
        2
    );
    let health = ask(&bus, "health").await;
    assert!(
        health["value"]["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["level"] == "ok")
    );
    running.stop().await.unwrap();
    drop(workers);
}

fn setup(bus: &MemoryHub) {
    bus.only("req.forge.*", &["operator"]);
    bus.rights(&json!({"unit":"bridge","identity":"bridge","per_host":true}));
    bus.grant("bridge", ready::SUBJECT);
}

fn unavailable(bus: &MemoryHub) -> Arc<StdMutex<Forge>> {
    setup(bus);
    Arc::new(StdMutex::new(Forge {
        unavailable: true,
        ..Default::default()
    }))
}

async fn send(bus: &MemoryHub, id: &str) {
    send_at(bus, id, HEAD).await;
}

async fn send_at(bus: &MemoryHub, id: &str, head: &str) {
    bus.connect("bridge.host-a")
        .publish(
            Draft::new(ready::SUBJECT, json!({"text":id,"branch":BRANCH}))
                .id(id)
                .about(About {
                    repo: Some("demo".into()),
                    issue: Some(12),
                    head: Some(head.into()),
                    ..Default::default()
                })
                .from_parts(worker("demo", 12), "implementor"),
        )
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn unreadable_aside_returns_control_to_the_kit_for_health() {
    let (bus, _) = MemoryHub::scripted();
    setup(&bus);
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let mut faults = fault::FailReads::new(ingress.hub.clone());
    faults.invalid = Some("doc.forge.aside.blocked");
    let mut running = serve_with(&ingress, Arc::new(faults)).await;
    send(&bus, "blocked").await;
    let status = running
        .wait(|s| s.stuck.is_some() || !s.handled.is_empty())
        .await;
    assert_eq!(status.stuck.unwrap().0, "blocked");
    let health = ask(&bus, "health").await;
    assert!(
        health["value"]["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["level"] == "fail" && c["detail"].as_str().unwrap().contains("blocked")),
        "{health}"
    );
    assert_eq!(state.lock().unwrap().posts, 0);
    running.stop().await.unwrap();
}

async fn skip_blocked(bus: &MemoryHub, ingress: &Arc<Ingress>, running: &mut Running, head: &str) {
    send_at(bus, "blocked", head).await;
    running.wait(|s| !s.handled.is_empty()).await;
    let mut held = ingress
        .hub
        .doc_watch("doc.forge.stuck.blocked")
        .await
        .unwrap();
    let workers = ready::workers(ingress);
    assert_eq!(held.next().await.unwrap().unwrap().value["hold"], "stuck");
    assert_eq!(ask(bus, "skip").await["state"], "done");
    drop(workers);
}

#[tokio::test(start_paused = true)]
async fn unskip_binds_only_the_latest_proved_push_once_after_publish_failure() {
    let (bus, _) = MemoryHub::scripted();
    setup(&bus);
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    assert_eq!(apply(&ingress, &ready_note(&ingress)).await, Handled::Done);
    {
        let mut f = state.lock().unwrap();
        f.head = NEXT;
        f.pulls[1]["head"]["sha"] = json!(NEXT);
        f.timeline = json!([push(82, NEXT), push(83, HEAD)]);
        f.ref_updates = vec![NEXT, HEAD, NEXT];
    }
    let mut moved = ready_note(&ingress);
    moved.env.about.as_mut().unwrap().head = Some(NEXT.into());
    assert!(matches!(apply(&ingress, &moved).await, Handled::Stuck(_)));
    let mut running = serve(&ingress).await;
    skip_blocked(&bus, &ingress, &mut running, NEXT).await;
    assert_eq!(
        bus.stored()
            .iter()
            .filter(|m| m.subject == "evt.forge.pr")
            .count(),
        2
    );
    state.lock().unwrap().timeline = json!([push(82, NEXT), push(83, HEAD), push(84, NEXT)]);
    bus.cut("evt.forge.pr", 0);
    assert_eq!(ask(&bus, "unskip").await["state"], "done");
    running.stop().await.unwrap();
    let moved = bus
        .stored()
        .into_iter()
        .filter(|m| m.subject == "evt.forge.pr")
        .map(|m| m.decode().unwrap())
        .filter(|m| m.env.about.as_ref().unwrap().head.as_deref() == Some(NEXT))
        .collect::<Vec<_>>();
    assert_eq!(moved.len(), 2);
    assert_eq!(moved[0].env.about.as_ref().unwrap().issue, Some(12));
    assert_eq!(
        moved[0].body,
        json!({"kind":"pull-request-synchronized",
        "push":84,"files":["units/demo/src/lib.rs"],"whole":true})
    );
    assert_eq!(moved[1].body["kind"], "pull-request-labelled");
    assert_eq!(state.lock().unwrap().posts, 1);
}

fn reconfigure(ingress: &mut Arc<Ingress>, change: &str) {
    let scope = json!([{"label":"unit:demo","paths":["units/demo/","docs/"]}]);
    let row = |writer: u64| json!({"repo":"demo","writer_id":writer,"scope":scope});
    let rows = match change {
        "widened" => vec![row(7)],
        "other writer" => vec![row(8)],
        "retired" => vec![],
        "unchanged" => return,
        _ => unreachable!(),
    };
    Arc::get_mut(ingress).unwrap().rows = table(rows);
}

#[tokio::test(start_paused = true)]
async fn skip_before_deferral_cannot_authorize_work_under_a_wider_assignment() {
    let (bus, _) = MemoryHub::scripted();
    setup(&bus);
    let state = Arc::new(StdMutex::new(Forge {
        path: "docs/new.md",
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    let faults = fault::FailReads::new(ingress.hub.clone());
    faults
        .reads
        .lock()
        .unwrap()
        .push_back("doc.forge.aside.blocked".into());
    let mut running = serve_with(&ingress, Arc::new(faults)).await;
    send(&bus, "blocked").await;
    let status = running
        .wait(|s| s.stuck.is_some() || !s.handled.is_empty())
        .await;
    assert_eq!(status.stuck.unwrap().0, "blocked");
    assert_eq!(ask(&bus, "skip").await["state"], "done");
    running.stop().await.unwrap();
    assert!(
        ingress
            .hub
            .doc_get("doc.forge.deferred.blocked")
            .await
            .unwrap()
            .is_none()
    );

    // The new row permits docs/new.md, but nothing saved the original
    // assignment before the operator skipped this delivery.
    let mut restarted = start(&bus, &state);
    reconfigure(&mut restarted, "widened");
    let running = serve(&restarted).await;
    let reply = ask(&bus, "unskip").await;
    running.stop().await.unwrap();
    assert_eq!(state.lock().unwrap().posts, 0);
    assert_eq!(reply["state"], "refused", "{reply}");
    // The operator has the answer, and can ask again.
    assert!(super::refused::events(&bus).is_empty());
}

#[tokio::test(start_paused = true)]
async fn unskip_finishes_a_committed_delivery_without_a_deferred_copy() {
    recover_delivery(false, "unchanged").await;
}

#[tokio::test(start_paused = true)]
async fn unskip_recognizes_a_delivery_drained_at_startup_without_a_deferred_copy() {
    for change in ["unchanged", "widened", "retired"] {
        recover_delivery(true, change).await;
    }
}

async fn recover_delivery(drain: bool, change: &str) {
    let (bus, _) = MemoryHub::scripted();
    setup(&bus);
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let hub = &ingress.hub;
    let mut running = serve(&ingress).await;
    let source = "doc.forge.deferred.blocked";
    let pending = record::key("demo", 40);
    // The ordinary delivery commits its snapshot before either failure.
    bus.cut("evt.forge.pr", 0);
    bus.cut(source, 0);
    send(&bus, "blocked").await;
    let status = running
        .wait(|s| s.stuck.is_some() || !s.handled.is_empty())
        .await;
    assert_eq!(status.stuck.unwrap().0, "blocked");
    assert_eq!(
        hub.doc_get(&pending).await.unwrap().unwrap().value["request"],
        "ready:blocked"
    );
    assert!(hub.doc_get(source).await.unwrap().is_none());
    assert_eq!(ask(&bus, "skip").await["state"], "done");

    if drain {
        running.stop().await.unwrap();
        let mut restarted = start(&bus, &state);
        reconfigure(&mut restarted, change);
        assert!(restarted.reconcile().await.unwrap().is_empty());
        assert!(
            hub.doc_get(&pending)
                .await
                .unwrap()
                .unwrap()
                .value
                .is_null()
        );
        running = serve(&restarted).await;
    }
    // Only the saved publication or its receipt can finish the override.
    state.lock().unwrap().unavailable = true;
    let reply = ask(&bus, "unskip").await;
    running.stop().await.unwrap();
    assert_eq!(reply["state"], "done", "{change}: {reply}");
    assert_eq!(
        hub.doc_get("doc.forge.aside.blocked")
            .await
            .unwrap()
            .unwrap()
            .value["unskip"]["given"],
        true
    );
    assert!(
        hub.doc_get(&pending)
            .await
            .unwrap()
            .unwrap()
            .value
            .is_null()
    );
    assert_eq!(state.lock().unwrap().posts, 1);
    assert_eq!(
        bus.stored()
            .into_iter()
            .filter(|m| m.subject == "evt.forge.pr" && m.decode().unwrap().body["whole"] == true)
            .count(),
        1
    );
}

#[tokio::test(start_paused = true)]
async fn uncommitted_unskip_cannot_inherit_a_replacement_assignment() {
    let (bus, _) = MemoryHub::scripted();
    let state = unavailable(&bus);
    let ingress = start(&bus, &state);
    let mut running = serve(&ingress).await;
    skip_blocked(&bus, &ingress, &mut running, HEAD).await;
    running.stop().await.unwrap();
    {
        let mut f = state.lock().unwrap();
        f.unavailable = false;
        f.path = "docs/new.md";
    }
    for (change, why) in [
        ("other writer", Some("changed after the Ready came")),
        ("retired", Some("has no [[forge.ready]] row")),
        // The scopes are read as they are now.
        ("widened", None),
    ] {
        let mut restarted = start(&bus, &state);
        reconfigure(&mut restarted, change);
        let running = serve(&restarted).await;
        let reply = ask(&bus, "unskip").await;
        match why {
            Some(why) => {
                assert_eq!(reply["state"], "refused", "{change}");
                assert!(reply.to_string().contains(why), "{reply}");
            }
            None => assert_eq!(reply["state"], "done", "{reply}"),
        }
        let posts = usize::from(why.is_none());
        assert_eq!(state.lock().unwrap().posts, posts, "{change}");
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn lost_unskip_lease_leaves_the_batch_for_fenced_replay_only() {
    for change in ["unchanged", "widened", "retired"] {
        replay_committed_unskip(change).await;
    }
}

async fn replay_committed_unskip(change: &str) {
    let (bus, clock) = MemoryHub::scripted();
    let state = unavailable(&bus);
    let ingress = start(&bus, &state);
    let hub = ingress.hub.clone();
    let first_hub = Arc::new(fault::FailReads::new(hub.clone()));
    let mut running = serve_with(&ingress, first_hub.clone()).await;
    skip_blocked(&bus, &ingress, &mut running, HEAD).await;
    state.lock().unwrap().unavailable = false;

    let pending = record::key("demo", 40);
    let mut committed = hub.doc_watch(&pending).await.unwrap();
    let aside = "doc.forge.aside.blocked";
    bus.cut("evt.forge.review", 0);
    bus.cut("evt.forge.review", 0);
    // The attempt acquires its lease but cannot renew it.
    bus.cut(aside, 1);
    first_hub
        .reads
        .lock()
        .unwrap()
        .push_back("doc.forge.deferred.blocked".into());
    let restart = async {
        first_hub.failed.notified().await;
        clock.advance(chrono::Duration::seconds(1));
        let first = committed.next().await.unwrap().unwrap();
        assert_eq!(first.value["request"], "unskip:blocked");
        // Both initial publishes failed. During backoff the original
        // attempt must release its stripe for the webhook to see 423.
        let opened = signed(
            "pull_request",
            json!({"repository":{"full_name":REPO},"action":"opened","pull_request":{"number":40}}),
        );
        assert!(ingress.lock(&pending).now_or_never().is_some());
        assert_eq!(delivery(&ingress, opened).await, Err(StatusCode::LOCKED));
        clock.advance(chrono::Duration::seconds(30));
        assert!(running.join().await.is_err());

        // The branch advances during downtime. There is no webhook for B.
        {
            let mut f = state.lock().unwrap();
            f.head = NEXT;
            f.pulls[1]["head"]["sha"] = json!(NEXT);
            f.first_push();
        }
        let mut restarted = start(&bus, &state);
        reconfigure(&mut restarted, change);
        let deferred = restarted.reconcile().await.unwrap();
        assert_eq!(deferred.len(), 1);
        let (repo, number) = deferred[0];
        assert_eq!(number, 40);
        assert_eq!(
            hub.doc_get(&pending).await.unwrap().unwrap().revision,
            first.revision
        );
        assert_ne!(
            hub.doc_get(aside).await.unwrap().unwrap().value["unskip"]["given"],
            true
        );
        assert!(!bus.stored().iter().any(|m| m.subject == "evt.forge.pr"));

        // The same override takes over only after expiry and retry.
        clock.advance(chrono::Duration::seconds(61));
        let faults = Arc::new(fault::FailReads::new(hub.clone()));
        let takeover = bus.gate(&format!("wrote:{aside}"));
        let mut second = serve_with(&restarted, faults.clone()).await;
        takeover.reached().await;
        let names = [
            aside.to_owned(),
            format!("doc.forge.binding.{}", crate::fact::digest(&("demo", 12))),
            pending.clone(),
        ];
        faults.reads.lock().unwrap().extend(names.clone());
        bus.cut("evt.forge.pr", 0);
        let retry = async {
            takeover.open();
            for name in names {
                tokio::select! {
                    ()=faults.failed.notified()=>(),
                    status=second.wait(|s| !s.answered.is_empty())=>panic!("override ended before retrying {name}: {status:?}"),
                }
                clock.advance(chrono::Duration::seconds(1));
            }
            // On takeover, a failed publish also releases the stripe
            // during backoff. No webhook arrives after the head moves.
            faults.failed.notified().await;
            assert!(restarted.lock(&pending).now_or_never().is_some());
            clock.advance(chrono::Duration::seconds(1));
        };
        tokio::join!(retry, restarted.refresh(repo, number));
        second
    };
    let (reply, second) = tokio::join!(ask(&bus, "unskip"), restart);
    assert_eq!(reply["state"], "done");
    second.stop().await.unwrap();
    assert_eq!(
        hub.doc_get(aside).await.unwrap().unwrap().value["unskip"]["given"],
        true
    );
    assert!(
        hub.doc_get(&pending)
            .await
            .unwrap()
            .unwrap()
            .value
            .is_null()
    );
    let snapshots = bus
        .stored()
        .into_iter()
        .filter(|m| m.subject == "evt.forge.pr")
        .map(|m| m.decode().unwrap())
        .filter(|m| m.body["kind"] == "pull-request-opened")
        .map(|m| (m.env.about.unwrap().head.unwrap(), m.body["whole"].clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        snapshots,
        [
            (HEAD.to_owned(), json!(true)),
            (NEXT.to_owned(), Value::Null)
        ]
    );
    assert_eq!(state.lock().unwrap().posts, 1);
}

#[tokio::test(start_paused = true)]
async fn uncertain_append_starts_a_worker_even_when_the_kit_skips_before_retry() {
    let (bus, clock) = MemoryHub::scripted();
    let state = unavailable(&bus);
    let ingress = start(&bus, &state);
    let hub = ingress.hub.clone();
    let cursor = format!("doc.forge.retry.{}", crate::fact::digest(&("demo", 12)));
    let slot = format!("{cursor}.0");
    let workers = ready::workers(&ingress);
    // The producer has read an empty slot. Commit that same slot
    // externally so its create sees an error despite the durable write.
    let empty = bus.gate(&format!("get:{slot}"));
    let mut advanced = hub.doc_watch(&cursor).await.unwrap();
    let mut running = serve(&ingress).await;
    send(&bus, "blocked").await;
    empty.reached().await;
    let msg = hub.fetch("blocked").await.unwrap().unwrap();
    hub.doc_create(&slot, ready::slot_for_test(&ingress, &msg).await)
        .await
        .unwrap();
    empty.open();
    let status = running
        .wait(|s| s.stuck.is_some() || !s.handled.is_empty())
        .await;
    assert_eq!(status.stuck.unwrap().0, "blocked");
    assert_eq!(ask(&bus, "skip").await["state"], "done");
    clock.advance(chrono::Duration::seconds(1));
    assert_eq!(advanced.next().await.unwrap().unwrap().value, 1);
    let health = ask(&bus, "health").await;
    assert!(
        health["value"]["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["level"] == "ok")
    );
    assert_eq!(state.lock().unwrap().posts, 0);
    running.stop().await.unwrap();
    drop(workers);
}
