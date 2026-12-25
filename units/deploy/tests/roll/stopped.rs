//! `deploy serve` as a service manager stops it.
use super::*;

/// The signal comes while deploy handles a tick, which waits for the tester's answer.
#[tokio::test]
async fn at_sigterm_the_service_finishes_its_message_and_exits_0() {
    let (_hub, f, mut service) = served("demo", None).await;
    let story = async {
        f.seed_builder().await;
        replace(f.hub("tester"), &format!("doc.tester.run.{RUN}")).await;
        f.tick().await;
        let mut requests = f.hub("tester").requests("tester").await.unwrap();
        let body = example("scheduler/evt.scheduler.tick.v1.examples/ok/slot")["body"].clone();
        let tick = Draft::new("evt.scheduler.tick", body);
        let tick = f.hub("scheduler").publish(tick).await.unwrap();
        (tick, requests.next().await.unwrap().unwrap())
    };
    let (tick, request) = tokio::select! {
        status = service.wait() => panic!("deploy stopped {status:?}"),
        held = story => held,
    };
    let asked = request.message.as_ref().unwrap();
    assert_eq!(asked.env.kind, "req.tester.again");
    let saved = async || f.hub("deploy").doc_get(SET).await.unwrap().unwrap().value;
    assert_ne!(saved().await["tick"], tick.id);

    let pid = service.id().unwrap() as i32;
    // SAFETY: the child is not waited for yet, so the ID is still its own.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let answer = Reply::value(json!({"id": RUN})).body(&asked.env.id);
    f.hub("tester").answer(asked, answer).await.unwrap();
    request.ack().await.unwrap();

    let status = service.wait().await.unwrap();
    assert_eq!(status.code(), Some(0), "{status:?}");
    assert_eq!(saved().await["tick"], tick.id);
}
