//! Ready routing through the kit with a scripted coordinator reply.
use super::*;
use crate::waits::Waits;

fn setup() -> (MemoryHub, ScriptedClock) {
    let (memory, clock) = fleet();
    memory.rights(
        &toml::from_str(include_str!(
            "../../../../../../contracts/coordinator/hub.toml"
        ))
        .unwrap(),
    );
    memory.unit("tester", "tester", true);
    (memory, clock)
}

async fn offer(memory: &MemoryHub, host: &str, repos: Value, waiting: u32) {
    let b = memory.connect(&format!("builder.{host}"));
    let t = memory.connect(&format!("tester.{host}"));
    let sign =
        json!({"host":host,"owner":0,"holds_secs":120,"runs":true,"buildable_repositories":repos});
    owner::replace(&b, &format!("doc.builder.sign.{host}"), sign)
        .await
        .unwrap();
    owner::replace(
        &t,
        &format!("doc.tester.alive.{host}"),
        json!({"every_s":30,"at":utc_stamp(t.clock().now())}),
    )
    .await
    .unwrap();
    for (hub, unit, slots) in [(&b, "builder", 4), (&t, "tester", 6)] {
        owner::replace(hub,&format!("doc.{unit}.resources.{host}"),
            json!({"host":host,"owner":0,"in_force":{"figures":{"slots":slots}},"used":if waiting>0{slots}else{0},"waiting":waiting})).await.unwrap();
    }
}

async fn answer(memory: &MemoryHub, host: &str) -> Message {
    let coordinator = memory.connect("coordinator");
    let mut stream = coordinator.requests("coordinator").await.unwrap();
    let got = stream.next().await.unwrap().unwrap();
    let m = got.message.as_ref().unwrap().clone();
    assert_eq!(m.env.kind, "req.coordinator.ready-placement");
    let choice = json!({"host":host,"reason":"room for both queues"});
    coordinator
        .answer(&m, Reply::value(choice).body(&m.env.id))
        .await
        .unwrap();
    got.ack().await.unwrap();
    m
}

fn enable(site: &Site) {
    site.worker.lane.cfg.waits.set(Waits {
        ready_placement: true,
        ..Waits::default()
    });
}

fn either() -> Message {
    let mut ask = placement::role_request(FIRST);
    ask.body["test"] = json!({"release":true});
    ask.body["ready_alternatives"] = json!([{"platform":"macos","arch":"aarch64"}]);
    ask
}

#[tokio::test(start_paused = true)]
async fn ready_placement_keeps_the_original_scope_and_rechecks_the_chosen_mac() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let ask = either();
    let route = || a.worker.route(a.h.as_ref(), &ask);
    assert_eq!(route().await.unwrap().as_deref(), Some(LINUX));
    enable(&a);
    enable(&b);
    offer(&memory, LINUX, json!(["demo"]), 8).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let (got, snapshot) = tokio::join!(route(), answer(&memory, MAC));
    assert_eq!(got.unwrap().as_deref(), Some(MAC));
    assert_eq!(snapshot.env.about, ask.env.about);
    assert_eq!(snapshot.body["author"], LINUX);
    assert_eq!(snapshot.body["candidates"].as_array().unwrap().len(), 2);
    let original = ask.to_json();
    let mut ask = ask;
    ask.env.host = Some(MAC.into());
    let mut row = b
        .worker
        .initial(b.h.as_ref(), FIRST, json!({"request":ask.to_json()}));
    offer(&memory, MAC, json!([]), 0).await;
    assert!(
        b.worker
            .admit_request(b.h.as_ref(), &ask, &mut row)
            .await
            .is_err()
    );
    offer(&memory, MAC, json!(["demo"]), 0).await;
    b.worker
        .admit_request(b.h.as_ref(), &ask, &mut row)
        .await
        .unwrap();
    assert_eq!(row["asked"]["request"], original);
    assert_eq!(row["ready_placement"], "room for both queues");
    assert_eq!(row["platform"], "macos");
    assert_eq!(row["arch"], "aarch64");
}

#[tokio::test(start_paused = true)]
async fn ready_placement_rejects_an_unlisted_answer_and_preserves_pins() {
    let (memory, _) = setup();
    let a = Site::new(&memory, LINUX).await;
    enable(&a);
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    offer(&memory, MAC, json!(["demo"]), 0).await;
    let mut ask = placement::role_request(FIRST);
    let (got, snapshot) = tokio::join!(a.worker.route(a.h.as_ref(), &ask), answer(&memory, MAC));
    assert!(got.is_err());
    assert_eq!(snapshot.body["platform"], "linux");
    assert_eq!(snapshot.body["candidates"].as_array().unwrap().len(), 1);
    ask.body["host"] = LINUX.into();
    assert_eq!(
        a.worker.route(a.h.as_ref(), &ask).await.unwrap().as_deref(),
        Some(LINUX)
    );
}
#[tokio::test(start_paused = true)]
async fn ready_placement_fence_keeps_one_link_through_no_pair_restart_and_again() {
    let (memory, _) = setup();
    let site = Site::new(&memory, LINUX).await;
    let h = &site.h;
    let worker = &site.worker;
    worker.admit();
    let _slot = worker.slots.acquire().await.unwrap();
    let mut old:Value=serde_json::from_str(include_str!("../../../../../../contracts/builder/doc.builder.build.v2.examples/ok/ready-replaced-after-absence.json")).unwrap();
    old.as_object_mut().unwrap().remove("replaced");
    let mut run:Value=serde_json::from_str(include_str!("../../../../../../contracts/tester/doc.tester.run.v2.examples/ok/ready-fenced-after-absence.json")).unwrap();
    let id = old["id"].as_str().unwrap();
    h.doc_create(&key(id), old.clone()).await.unwrap();
    let name = format!("doc.tester.run.{}", run["id"].as_str().unwrap());
    let tester = memory.connect("tester.host-b");
    run["head"] = "c".repeat(40).into();
    owner::replace(&tester, &name, run.clone()).await.unwrap();
    assert!(worker.rebuild_ready(h, &name).await.unwrap());
    assert_eq!(get(h.as_ref(), id).await.unwrap().value, old);
    run["head"] = old["head"].clone();
    owner::replace(&tester, &name, run.clone()).await.unwrap();
    // Nobody has a live pair. The link still commits the successor's sole id.
    assert!(worker.rebuild_ready(h, &name).await.is_err());
    let linked = get(h.as_ref(), id).await.unwrap().value;
    assert_eq!(linked["replaced"]["ready_run"], run["id"]);
    assert_eq!(linked["host"], MAC);
    assert_eq!(linked["status"], "pass");
    let by = linked["replaced"]["by"].as_str().unwrap();
    assert!(h.doc_get(&key(by)).await.unwrap().is_none());
    let fresh = Site::new(&memory, LINUX).await;
    let restarted = &fresh.worker;
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    restarted.admit();
    let _busy = restarted.slots.acquire().await.unwrap();
    let (got, _) = tokio::join!(restarted.rebuild_ready(h, &name), answer(&memory, LINUX));
    assert!(got.unwrap());
    assert!(restarted.rebuild_ready(h, &name).await.unwrap());
    let next = get(h.as_ref(), by).await.unwrap().value;
    assert_eq!(next["host"], LINUX);
    assert_eq!(next["asked"], old["asked"]);
    assert_eq!(next["replaces"], id);
    assert_eq!(next["ready_placement"], "room for both queues");
    assert!(next["reused"].is_null());
    let mut again = either();
    again.env.kind = "req.builder.again".into();
    again.body = json!({"id":id});
    let reply = restarted.request(h.clone(), &again).await.unwrap();
    assert_eq!(reply.value.unwrap()["id"], by);
    assert_eq!(h.doc_keys(PREFIX).await.unwrap().len(), 2);
}
