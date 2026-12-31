//! A restart request beside an order on the same host.
use super::*;

async fn hold(f: &Fleet) {
    let h = f.hub("rules");
    let doc = h.doc_get(RULES).await.unwrap().unwrap();
    let row =
        json!({"id":7,"host":"demo","restart":true,"reason":"kernel","by":"deploy","at":BOOT});
    let rules = json!({"dispatch_hold":{"next":8,"holds":[row]}});
    h.doc_update(RULES, rules, doc.revision).await.unwrap();
}

async fn turn(f: &Fleet, p: &Plan, local: &Fake) -> Option<PathBuf> {
    let mut store = Store::load(f.hub("deploy"), "demo").await.unwrap();
    let units = |unit: &str| (unit == "builder").then_some(local as &dyn Helper);
    let turn = store.turn(p, &f.opts, &f.schemas, units);
    turn.await.unwrap()
}

async fn fleet() -> (Fleet, hgl_ai_kit::Running) {
    let (mut f, running) = memory().await;
    f.opts.agent = Some(hgl_ai_deploy::local::Config {
        platform: "linux-x86_64".into(),
        units: Default::default(),
        observed: Default::default(),
        reboot: "/reboot".into(),
        lock: "/lock".into(),
    });
    (f, running)
}

#[tokio::test(start_paused = true)]
async fn a_restart_goes_on_behind_a_broken_unit() {
    let (f, running) = fleet().await;
    f.seed().await;
    let p = f.tick().await;
    let mut local = Fake::new(true);
    local.broken = true;
    assert_eq!(turn(&f, &p, &local).await, None);
    let broken = f.report().await["units"].clone();
    assert_eq!(broken["builder"]["state"], "broken");

    hold(&f).await;
    let calls = local.calls.lock().unwrap().len();
    let p = f.tick().await;
    assert_eq!(turn(&f, &p, &local).await, Some("/reboot".into()));
    let report = f.report().await;
    assert_eq!(report["restarts"]["7"]["Rebooting"], BOOT);
    // The order and the stop are as they were, before and after the reboot.
    let later = "20261218T030000Z";
    let h = f.hub("deploy");
    let mut doc = h.doc_get(HOST).await.unwrap().unwrap();
    doc.value["boot"] = json!(later);
    h.doc_update(HOST, doc.value, doc.revision).await.unwrap();
    let (reboot, cleared) = tokio::join!(
        turn(&f, &p, &local),
        f.answer("rules", "req.rules.set", json!({"changed":3}))
    );
    assert_eq!(reboot, None);
    assert_eq!(cleared.body["key"], "dispatch_hold.7");
    let report = f.report().await;
    assert_eq!(report["restarts"]["7"], "Done");
    for (key, value) in broken["builder"].as_object().unwrap() {
        if key != "last_round" {
            assert_eq!(report["units"]["builder"][key], *value, "{key}");
        }
    }
    assert_eq!(local.calls.lock().unwrap().len(), calls);
    assert_eq!(f.tick().await.flight.unwrap().id(), p.flight.unwrap().id());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_restart_waits_for_a_healthy_roll() {
    let (f, running) = fleet().await;
    f.seed_builder().await;
    let h = f.hub("deploy");
    let mut doc = h.doc_get(HOST).await.unwrap().unwrap();
    doc.value["services"] = json!(["builder"]);
    h.doc_update(HOST, doc.value, doc.revision).await.unwrap();
    hold(&f).await;
    let p = f.tick().await;
    let local = Fake::new(false);
    for _ in 0..2 {
        assert_eq!(turn(&f, &p, &local).await, None);
        let report = f.report().await;
        assert_eq!(report["units"]["builder"]["state"], "verifying");
        assert_eq!(report["restarts"], json!({}));
    }
    let mut up = example("common/up.v1.examples/ok/started")["body"].clone();
    up["running_commit"] = json!(MAIN);
    up["boot"] = json!(BOOT);
    up["host"] = json!("demo");
    let mut health = example("common/health.v1.examples/ok/healthy");
    health["id"] = up["id"].clone();
    health["version"] = up["running_version"].clone();
    let up = Draft::new("evt.builder.up", up);
    f.hub("builder").publish(up).await.unwrap();
    let p = f.tick().await;
    let builder = f.hub("builder");
    let mut asked = builder.requests("builder").await.unwrap();
    let (reboot, ()) = tokio::join!(turn(&f, &p, &local), async {
        let delivery = asked.next().await.unwrap().unwrap();
        let m = delivery.message.as_ref().unwrap();
        let reply = Reply::value(health).body(&m.env.id);
        builder.answer(m, reply).await.unwrap();
        delivery.ack().await.unwrap();
    });
    assert_eq!(reboot, None);
    let report = f.report().await;
    assert_eq!(report["units"]["builder"]["build"], BUILD);
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert_eq!(turn(&f, &p, &local).await, Some("/reboot".into()));
    running.stop().await.unwrap();
}
