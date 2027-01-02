//! Independent failures of persisted watches and document reads.
use super::*;

#[tokio::test]
async fn a_missing_retry_deadline_does_not_stop_timeline_wakes() {
    use futures::FutureExt;
    let (p, unit, ctx, mut label) = setup().await;
    let key = "doc.coordinator.asks";
    let bad = json!({"asks":[{"repo":"demo","issue":13,"trigger":1,
        "since":"2026-12-01T00:00:00Z","unanswered":true}]});
    let revision = ctx.hub.doc_create(key, bad.clone()).await.unwrap();
    let watch = hgl_ai_coordinator::watch(ctx.hub.clone(), Live::default(), Default::default());
    tokio::pin!(watch);
    let ended = watch.as_mut().now_or_never();
    assert!(ended.is_none(), "{ended:?}");
    caught_up(&p, 10).await;
    ctx.hub
        .doc_create(
            "doc.coordinator.waits",
            json!({"waits":[
        {"repo":"demo","issue":12,"through":10}]}),
        )
        .await
        .unwrap();
    assert!(watch.as_mut().now_or_never().is_none());
    assert_eq!(wakes(&p).len(), 1);
    // A wake must also get through the serial handler before it can take
    // the next assignment. Neither task has a land ask.
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();
    assert_eq!(d.handle(&ctx, &wakes(&p)[0]).await, Handled::Done);
    inject(&p, &mut label);
    fold(&p, &label).await;
    assert_eq!(d.handle(&ctx, &label).await, Handled::Done);
    assert_eq!(crate::room::assigned(&p), [2385]);
    assert!(answering.findings().is_empty());
    let kept = ctx.hub.doc_get(key).await.unwrap().unwrap();
    assert_eq!((kept.revision, &kept.value), (revision, &bad));
    let checks = service().checks(&ctx).await;
    let check = checks.iter().find(|c| c.name == "land-asks").unwrap();
    assert_eq!(check.level, hgl_ai_kit::Level::Warn);
    assert!(check.detail.contains(key));

    let mut repaired = bad;
    repaired["asks"][0]["at"] = json!("2026-12-01T00:00:00Z");
    ctx.hub.doc_update(key, repaired, revision).await.unwrap();
    let retried = || {
        all(&p, "evt.coordinator.decision")
            .iter()
            .any(|m| m.body["rule"] == "land-again")
    };
    assert!(watch.as_mut().now_or_never().is_none());
    assert!(!retried());
    let delay = hgl_ai_coordinator::Tuning::default().accounts_look_seconds;
    p.clock.advance(chrono::Duration::seconds(delay as i64));
    assert!(watch.as_mut().now_or_never().is_none());
    assert!(retried());
}

#[tokio::test]
async fn a_failed_retained_read_is_not_a_missing_policy() {
    let (_p, _, ctx, _) = setup().await;
    let key = "doc.rules.rules";
    let revision = ctx.hub.doc_get(key).await.unwrap().unwrap().revision;
    let mut hub = Altered::new(&ctx);
    hub.fail_revision = true;
    let error = hgl_ai_coordinator::review_policy::PolicyDoc::read(&hub)
        .await
        .unwrap_err();
    assert!(
        error.contains(key)
            && error.contains(&revision.0.to_string())
            && error.contains("revision read failed"),
        "{error}"
    );
}

#[tokio::test]
async fn policy_read_failure_retries_the_ready_without_escalating() {
    let (p, unit, ctx, ready) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    let mut hub = Altered::new(&ctx);
    hub.fail_revision = true;
    let mut broken = ctx.clone();
    broken.hub = Arc::new(hub);
    let result = service().handle(&broken, &ready).await;
    assert!(
        matches!(&result, Handled::Stuck(why) if why.contains("doc.rules.rules")),
        "{result:?}"
    );
    assert!(decisions(&p, "escalate").is_empty());
    assert!(asks(&p).is_empty());
    play(&ctx, &ready).await;
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn adding_a_wait_leaves_the_existing_reader_and_bound_alone() {
    let (p, _, ctx, _) = setup().await;
    let key = "doc.coordinator.waits";
    let (watching, calls) = counted(&ctx);
    let watch = hgl_ai_coordinator::watch(watching.hub, Live::default(), Default::default());
    tokio::pin!(watch);
    // Idle notifications can repeat for one revision. Wait for the read
    // caused by each edit before examining the calls made for that edit.
    let mut read = async |issue: u64| {
        let gate = p.hub.gate(&format!("get:doc.state.timeline.demo.{issue}"));
        tokio::select! {
            never = &mut watch => match never {},
            () = gate.reached() => gate.open(),
        }
    };
    let first = json!({"repo":"demo","issue":12,"through":10});
    let second = json!({"repo":"demo","issue":13,"through":15});
    let revision = ctx
        .hub
        .doc_create(key, json!({"waits":[first]}))
        .await
        .unwrap();
    read(12).await;
    calls.lock().unwrap().clear();
    let revision = ctx
        .hub
        .doc_update(key, json!({"waits":[first,second]}), revision)
        .await
        .unwrap();
    read(13).await;
    {
        let calls = calls.lock().unwrap();
        for op in ["doc_watch", "doc_get"] {
            assert!(
                calls.contains(&format!("{op} doc.state.timeline.demo.13")),
                "{calls:?}"
            );
            assert!(
                !calls.contains(&format!("{op} doc.state.timeline.demo.12")),
                "{calls:?}"
            );
        }
    }
    calls.lock().unwrap().clear();
    let mut moved = first;
    moved["through"] = json!(20);
    ctx.hub
        .doc_update(key, json!({"waits":[moved]}), revision)
        .await
        .unwrap();
    read(12).await;
    let calls = calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|c| c == "doc_get doc.state.timeline.demo.12"),
        "{calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("doc_watch doc.state.timeline.")),
        "{calls:?}"
    );
}

#[tokio::test]
async fn placement_read_failure_leaves_the_decisions_visible() {
    let (p, _, ctx, _) = setup().await;
    caught_up(&p, 0).await;
    let mut decision = event(
        "coordinator/evt.coordinator.decision.v2.examples/ok/review",
        1,
    );
    let about = decision.env.about.as_mut().unwrap();
    about.repo = Some("demo".into());
    about.issue = Some(12);
    inject(&p, &mut decision);
    let task = hgl_ai_coordinator::Task {
        repo: "demo".into(),
        issue: 12,
    };
    let key = "doc.builder.build.20261228-051000-000001";
    p.connect("builder.host-b")
        .doc_create(key, json!({}))
        .await
        .unwrap();
    let mut hub = Altered::new(&ctx);
    let failed = hgl_ai_kit::HubError::Invalid("document read failed".into());
    hub.fail_document = Some((key.into(), failed));
    let (done, beside) = hgl_ai_coordinator::why::why(&hub, &task, &Default::default())
        .await
        .unwrap();
    assert_eq!(done.value["decisions"][0]["id"], decision.env.id);
    assert!(beside.iter().any(|line| line.contains(key)), "{beside:?}");
}
