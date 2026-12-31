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
    let serve = async {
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
    let context = ctx(&h);
    let (routed, ()) = tokio::join!(small.request_host(&context, &request), serve);
    assert_eq!(routed.unwrap().as_deref(), Some("test-b"));

    let rev = peer.doc_update(&resource, report(GIB), rev).await.unwrap();
    two.row(OLD, "test-a", &mac(), |r| r["status"] = "queued".into())
        .await;
    let row = get(h.as_ref(), OLD).await.unwrap();
    let mut changes = h.doc_watch(&key(OLD)).await.unwrap();
    changes.next().await.unwrap().unwrap();
    let waiting = small
        .jobs
        .wait_for_budget(h.as_ref(), &row.value, 2 * GIB, true);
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
    };
    let (stays, ()) = tokio::join!(waiting, grow);
    assert!(!stays.unwrap());
    let moved = changes.next().await.unwrap().unwrap();
    assert_eq!(moved.value["host"], "test-b");
    assert_eq!(moved.value["status"], "queued");
    assert!(moved.value["reason"].is_null());
}

#[tokio::test(start_paused = true)]
async fn a_retry_passes_over_the_tester_that_refused_its_memory_budget() {
    let mut two = Two::new();
    let (h, small) = tester(&mut two, "test-a", "test-b", 1);
    let (peer, _) = tester(&mut two, "test-b", "test-a", 2);
    peer.doc_create(&format!("{}test-b", resources::IN_FORCE), report(2 * GIB))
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
