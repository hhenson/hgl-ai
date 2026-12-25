//! hgl-ai#4311: a task that closed is given out again, once its issue is opened again.
use super::*;

const DECISION: &str = "evt.coordinator.decision.v2";

/// The closure of the second life fences its runs as the first one did.
#[tokio::test]
async fn a_task_that_is_given_out_again_has_its_builds_tested() {
    let e = Examples::new();
    let manifest = UnitToml::load(&e.manifest()).unwrap();
    for restart in [false, true] {
        let mut p = Player::new(&e.roots()).unwrap();
        p.limit_reads(&manifest);
        let dir = tempfile::tempdir().unwrap();
        let (built, server) = pack(&p).await;
        let (mut w, mut service) = start(&p, &e, dir.path()).await;
        let mut decide = fixture(&p, DECISION, "assign.json");
        decide["env"]["about"] = built["env"]["about"].clone();
        let assign = decide["body"].clone();
        let mut closing = assign.clone();
        closing["action"] = "closed".into();
        closing.as_object_mut().unwrap().remove("note");

        decide["env"]["id"] = "first-close".into();
        decide["body"] = closing.clone();
        let first = p.give_raw(DECISION, &decide).unwrap();
        service
            .wait(|s| s.handled.iter().any(|(at, _, _)| *at == first))
            .await;
        deliver_build(&mut p, &mut service, &built).await;
        w.drained().await;
        let ended = events(&p, "evt.tester.not_run");
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].body["reason"], "ended");

        decide["env"]["id"] = "second-life".into();
        decide["body"] = assign.clone();
        deliver(&mut p, &mut service, DECISION, &decide).await;
        // The hub can give the first closure again, also to a tester that starts.
        p.hub.redeliver(&first);
        if restart {
            service.stop().await.unwrap();
            w.shutdown().await;
            (w, service) = start(&p, &e, dir.path()).await;
        }
        let mut again = fixture(&p, "req.tester.again.v1", "coordinator.json");
        again["body"]["id"] = ended[0].body["id"].clone();
        let reply = ask(&mut p, &mut service, "req.tester.again.v1", &again).await;
        assert_eq!(reply.state, State::Accepted, "{reply:?}");
        w.drained().await;
        let verdicts = events(&p, "evt.tester.verdict");
        assert_eq!(verdicts.len(), 1);
        assert_eq!(verdicts[0].body["status"], "pass");

        decide["env"]["id"] = "second-close".into();
        decide["body"] = closing.clone();
        deliver(&mut p, &mut service, DECISION, &decide).await;
        let run = format!(
            "doc.tester.run.{}",
            verdicts[0].body["id"].as_str().unwrap()
        );
        let run = p.connect("tester").doc_get(&run).await.unwrap().unwrap();
        assert_eq!(run.value["gone"], true);
        again["env"]["id"] = "after-the-second-close".into();
        ask(&mut p, &mut service, "req.tester.again.v1", &again).await;
        w.drained().await;
        assert_eq!(events(&p, "evt.tester.not_run").len(), 2);
        assert_eq!(events(&p, "evt.tester.verdict").len(), 1);

        service.stop().await.unwrap();
        w.shutdown().await;
        server.abort();
        let errors = p.check_published(&manifest);
        assert!(errors.is_empty(), "{errors:?}");
    }
}
