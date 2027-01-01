use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};

const GIB: u64 = 1 << 30;
const BUILD: &str = "20261218-172000-ab0015";

fn tester(two: &mut Two, host: &str, peer: &str, budget: u64) -> (Bus, Tester) {
    two.tester_with_resources(
        host,
        mac(),
        &[(peer, mac())],
        json!({"concurrency":1,"step_pool_gib":budget,"step_reserve_gib":0}),
    )
}

fn report(budget: u64) -> Value {
    json!({"in_force":{"pool_bytes":budget,"figures":{"slots":1}},"used":0})
}

async fn presence(h: &dyn Hub) {
    let name = format!("doc.tester.alive.{}", h.host().unwrap());
    h.doc_create(&name, json!({"at":utc_stamp(h.clock().now()),"every_s":60}))
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn named_memory_places_only_the_selected_steps_and_waits_for_a_fitting_host() {
    let mut two = Two::new();
    let (h, small) = tester(&mut two, "test-a", "test-b", 1);
    let (peer, _) = tester(&mut two, "test-b", "test-a", 2);
    let resource = format!("{}test-b", resources::IN_FORCE);
    let rev = peer.doc_create(&resource, report(2 * GIB)).await.unwrap();
    let mut b = two.example("doc.builder.build.v2", "gate-pass-replaced.json");
    b.as_object_mut().unwrap().remove("replaced");
    b["id"] = BUILD.into();
    b["host"] = "test-a".into();
    b["platform"] = mac().platform.into();
    b["arch"] = mac().arch.into();
    b["steps"] = json!([{"name":"pack","status":"pass","artifacts":["artifacts/pack/tests.toml"]}]);
    two.p
        .connect("builder")
        .doc_create(&format!("{}{BUILD}", lane::BUILDS), b.clone())
        .await
        .unwrap();

    let hub = &two.p.hub;
    hub.unit("builder", "builder", true);
    hub.only("req.builder.artifact", &["tester"]);
    let builder = hub.connect("builder.test-a");
    let mut asks = builder.requests("builder").await.unwrap();
    let unit = b["unit"].as_str().unwrap();
    let repo = b["repo"].as_str().unwrap();
    let recipe = format!(
        "repo='{repo}'\nunit='{unit}'\n\
         [[step]]\nname='unit'\nrun='suite'\nmemcap_gb=2\n\
         [[step]]\nname='other'\nrun='suite'\nmemcap_gb=3\n"
    );
    let mut serve = async || {
        let delivery = asks.next().await.unwrap().unwrap();
        let m = delivery.message.as_ref().unwrap();
        let value = json!({"size":recipe.len(),"mode":0o644,"data":STANDARD.encode(&recipe)});
        builder
            .answer(m, Reply::value(value).body(&m.env.id))
            .await
            .unwrap();
        delivery.ack().await.unwrap();
    };

    let mut request = two.example("req.tester.run.v1", "custom.json");
    request["body"]["build"] = BUILD.into();
    request["body"]["repo"] = b["repo"].clone();
    request["body"]["steps"] = json!(["unit"]);
    let request = message(&request);
    two.p.clock.set(request.env.time);
    presence(peer.as_ref()).await;
    let context = ctx(&h);
    let (routed, ()) = tokio::join!(small.request_host(&context, &request), serve());
    assert_eq!(routed.unwrap().as_deref(), Some("test-b"));

    let name = "doc.tester.alive.test-b";
    let sign = peer.doc_get(name).await.unwrap().unwrap();
    let expired = utc_stamp(peer.clock().now() - chrono::Duration::minutes(10));
    let sign = peer
        .doc_update(name, json!({"at":expired,"every_s":60}), sign.revision)
        .await
        .unwrap();
    assert_eq!(
        small.jobs.run_order(h.as_ref(), &b, 2 * GIB, None).await[0],
        "test-a"
    );
    let rev = peer.doc_update(&resource, report(GIB), rev).await.unwrap();
    let reply = small.request(&context, &request).await;
    let value = reply.value.expect("accepted run");
    let id = value["id"].as_str().unwrap();
    let mut changes = h.doc_watch(&key(id)).await.unwrap();
    assert_eq!(
        changes.next().await.unwrap().unwrap().value["status"],
        "queued"
    );
    let cancel = Cancel::default();
    let begun = AtomicBool::new(false);
    let waiting = small.jobs.run_job(h.clone(), id, &cancel, &begun);
    let grow = async {
        let queued = changes.next().await.unwrap().unwrap();
        assert_eq!(queued.value["status"], "queued");
        assert_eq!(
            queued.value["reason"],
            format!(
                "waiting for a tester with a step budget of {} bytes",
                2 * GIB
            )
        );
        peer.doc_update(&resource, report(2 * GIB), rev)
            .await
            .unwrap();
        peer.doc_update(
            name,
            json!({"at":utc_stamp(peer.clock().now()),"every_s":60}),
            sign,
        )
        .await
        .unwrap();
    };
    let (result, (), ()) = tokio::join!(waiting, grow, serve());
    result.unwrap();
    assert!(!begun.load(Ordering::Relaxed));
    let moved = changes.next().await.unwrap().unwrap();
    assert_eq!(moved.value["host"], "test-b");
    assert_eq!(moved.value["status"], "queued");
    assert!(moved.value["reason"].is_null());
}

#[tokio::test(start_paused = true)]
async fn a_retry_passes_over_the_tester_that_refused_its_memory_budget() {
    let mut two = Two::new();
    let (h, small) = two.tester_with_resources(
        "test-a",
        mac(),
        &[("test-b", mac()), ("test-c", mac())],
        json!({"concurrency":1,"step_pool_gib":1,"step_reserve_gib":0}),
    );
    let (peer, _) = tester(&mut two, "test-b", "test-a", 2);
    let (other, _) = tester(&mut two, "test-c", "test-a", 1);
    presence(peer.as_ref()).await;
    presence(other.as_ref()).await;
    let mut busy = report(2 * GIB);
    busy["used"] = 1.into();
    peer.doc_create(&format!("{}test-b", resources::IN_FORCE), busy)
        .await
        .unwrap();
    other
        .doc_create(&format!("{}test-c", resources::IN_FORCE), report(GIB))
        .await
        .unwrap();
    two.row(OLD, "test-a", &mac(), |r| {
        r["status"] = "not-run".into();
        r["steps"] = json!([{"reason":format!(
            "requests {} bytes, host step budget is {} bytes", 2 * GIB, GIB
        )}]);
    })
    .await;
    let mut again = two.example("req.tester.again.v1", "coordinator.json");
    again["body"]["id"] = OLD.into();
    let host = small
        .request_host(&ctx(&h), &message(&again))
        .await
        .unwrap();
    assert_eq!(host.as_deref(), Some("test-b"));
}

#[tokio::test(start_paused = true)]
async fn a_smaller_pool_prevents_the_queued_to_running_write() {
    let mut two = Two::new();
    let (h, tester) = tester(&mut two, "test-a", "test-b", 2);
    two.row(OLD, "test-a", &mac(), |r| r["status"] = "queued".into())
        .await;
    let mut turn = tester.jobs.enter(OLD);
    turn.acquire(&Cancel::default()).await.unwrap();
    tester
        .jobs
        .lane
        .set_step_figures(json!({"step_pool_gib":1}))
        .unwrap();
    let result = tester
        .jobs
        .begin(h.as_ref(), OLD, Some(&mut turn), 2 * GIB)
        .await;
    assert!(result.unwrap_err().is::<BudgetChanged>());
    drop(turn);
    assert_eq!(
        get(h.as_ref(), OLD).await.unwrap().value["status"],
        "queued"
    );
}
