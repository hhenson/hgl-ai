//! The record of the passing Ready run in a review request (#7199).
use super::super::landing::give;
use super::disputes::said;
use super::*;

const NONE: &str = "The coordinator has no result of a passing Ready run at this head.";
const RECORD: &str = "The record of the passing Ready run.";

/// The tester's verdict on a Ready build of the task's implementor.
fn verdict(p: &Player, id: &str, head: &str, edit: impl FnOnce(&mut Message)) -> Message {
    let mut m = event("tester/evt.tester.verdict.v2.examples/ok/ready-merged", 0);
    m.env.id = format!("run-{id}-v");
    let a = m.env.about.as_mut().unwrap();
    a.issue = Some(12);
    a.head = Some(head.into());
    m.body["id"] = json!(id);
    m.body["head"] = json!(head);
    m.body["notify_parts"]["issue"] = json!(12);
    edit(&mut m);
    inject(p, &mut m);
    m
}

const RUN: &str = "20261220-020200-cd0001";

async fn build(p: &Player) {
    let mut doc = example("builder/doc.builder.build.v2.examples/ok/ready-worker.json");
    doc["id"] = json!("20261220-020100-ab0001");
    doc["host"] = json!("build-a");
    doc["status"] = json!("pass");
    doc["wall_ms"] = json!(61_000);
    doc["steps"] = json!([{"name":"clippy","status":"pass","wall_ms":900}]);
    let key = "doc.builder.build.20261220-020100-ab0001";
    let hub = p.connect(&p.identity("builder"));
    hub.doc_create(key, doc).await.unwrap();
}

#[tokio::test]
async fn a_review_request_has_the_record_of_the_run_at_its_head() {
    let (mut p, unit, ctx, _) = setup_route(14, true, false).await;
    upgrade(&p, 20);
    let _a = p.answer_requests(&unit).await;
    build(&p).await;
    let run = verdict(&p, RUN, HEAD, |_| ());
    give(&ctx, &run).await;
    give(&ctx, &run).await;
    // A later run at another head is not this one's.
    let other = verdict(&p, "20261220-030200-cd0002", NEXT, |_| ());
    give(&ctx, &other).await;
    assert!(asks(&p).is_empty());
    give(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
    let notes = asks(&p);
    assert_eq!(notes.len(), 1);
    let shown = text(&notes[0]);
    // It stands outside the quote of the author's words.
    let own = shown.lines().position(|l| l.starts_with(RECORD)).unwrap();
    assert!(shown.lines().position(|l| l == "> Ready").unwrap() < own);
    for line in [
        format!("- head {HEAD}"),
        "- base 1111111111111111111111111111111111111111: merged onto it".into(),
        "- build 20261220-020100-ab0001 on build-a: pass, 1 min 1 s".into(),
        "- test step unit: pass, time not stated".into(),
        "- build step clippy: pass, 900 ms".into(),
    ] {
        assert!(shown.lines().any(|l| l == line), "{line}\n{shown}");
    }
    assert!(shown.contains(&format!("- test run {RUN} on test-a")));
    assert!(!shown.contains("cd0002") && !shown.contains(NONE));
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// The tester's first version of the verdict is of the head alone.
#[tokio::test]
async fn a_verdict_of_the_first_version_counts_too() {
    let (p, unit, ctx, _) = setup_route(14, true, false).await;
    upgrade(&p, 20);
    let _a = p.answer_requests(&unit).await;
    let run = verdict(&p, RUN, HEAD, |m| {
        m.env.v = 1;
        let body = m.body.as_object_mut().unwrap();
        body.remove("base_sha");
        body.remove("tree");
    });
    give(&ctx, &run).await;
    give(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
    let notes = asks(&p);
    let shown = text(&notes[0]);
    assert!(shown.contains("\n- tree not stated\n- base: none, the head alone\n"));
    assert!(shown.contains("on build-a: its record is gone"));
}

#[tokio::test]
async fn a_run_that_proves_nothing_gives_no_record() {
    for case in ["none", "fail", "gate", "topic", "replaced"] {
        let (p, unit, ctx, _) = setup_route(14, true, false).await;
        upgrade(&p, 20);
        let _a = p.answer_requests(&unit).await;
        if case != "none" {
            let m = verdict(&p, RUN, HEAD, |m| match case {
                "fail" => {
                    m.body["status"] = json!("fail");
                    m.body["word"] = json!("fail");
                }
                "gate" => {
                    m.env.v = 1;
                    m.body["purpose"] = json!("gate");
                    m.body.as_object_mut().unwrap().remove("notify_parts");
                }
                "topic" => {
                    m.body["notify_parts"] =
                        json!({"kind":"topic","name":"designer","repo":"demo","issue":12});
                }
                _ => (),
            });
            give(&ctx, &m).await;
        }
        if case == "replaced" {
            let mut doc = example("tester/doc.tester.run.v2.examples/ok/ready-worker.json");
            doc["id"] = json!(RUN);
            doc["head"] = json!(HEAD);
            doc["replaced"] = json!({"by":"20261220-040200-cd0003"});
            let hub = p.connect(&p.identity("tester"));
            hub.doc_create(&format!("doc.tester.run.{RUN}"), doc)
                .await
                .unwrap();
        }
        give(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
        let notes = asks(&p);
        assert_eq!(notes.len(), 1, "{case}");
        let shown = text(&notes[0]);
        assert!(shown.contains(NONE) && !shown.contains(RECORD), "{case}");
    }
}

#[tokio::test]
async fn a_verdict_of_another_sender_or_task_is_refused() {
    let (p, _, ctx, _) = setup_route(14, true, false).await;
    upgrade(&p, 20);
    let refused = async |m: Message| {
        let done = service().handle(&ctx, &m).await;
        assert!(matches!(done, Handled::Refused(_)), "{done:?}");
    };
    refused(verdict(&p, RUN, HEAD, |m| {
        m.env.sender = "bridge.host-a".into()
    }))
    .await;
    let id = "20261220-020200-cd0004";
    refused(verdict(&p, id, HEAD, |m| {
        m.body["notify_parts"]["issue"] = json!(13);
    }))
    .await;
    let id = "20261220-020200-cd0005";
    refused(verdict(&p, id, HEAD, |m| m.body["head"] = json!(NEXT))).await;
}
