use super::*;
use futures::StreamExt;
use hgl_ai_kit::{Answer, Running};

async fn serve(ingress: &Arc<Ingress>) -> Running {
    let hub = ingress.hub.clone();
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
    let until = operator.clock().now() + chrono::Duration::minutes(1);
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
async fn persistent_write_failure_can_be_skipped_and_unskip_must_actually_publish() {
    let (bus, _) = MemoryHub::scripted();
    bus.only("req.forge.*", &["operator"]);
    bus.rights(&json!({"unit":"bridge","identity":"bridge","per_host":true}));
    bus.grant("bridge", ready::SUBJECT);
    let state = Arc::new(StdMutex::new(Forge {
        delay_commit: true,
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    let hub = ingress.hub.clone();
    let mut running = serve(&ingress).await;
    let bridge = bus.connect("bridge.host-a");
    for id in ["blocked", "behind"] {
        bridge
            .publish(
                Draft::new(ready::SUBJECT, json!({"text":id,"branch":BRANCH}))
                    .id(id)
                    .about(About {
                        repo: Some("demo".into()),
                        issue: Some(12),
                        head: Some(HEAD.into()),
                        ..Default::default()
                    })
                    .from_seat("seat-a", "implementor"),
            )
            .await
            .unwrap();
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
