//! What a request for more work says of a task with a pull request.
use super::*;
use crate::refill::{asks, used};
use hgl_ai_coordinator::{Kept, Refiller, Tuning};

#[tokio::test]
async fn a_request_for_work_names_the_files_of_the_pull_request_in_hand() {
    for (refill_files, files, whole) in [(200, json!(["design/card"]), true), (0, json!([]), false)]
    {
        let (p, _, ctx, _) = setup_route(19, false, true).await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            asks(r, &["demo"]);
            r["tasks_in_hand"] = json!(9);
            r["dispatch_hold"]["holds"] = json!([]);
            let impls = json!({"role":"impl","class":"complex","models":[
                {"model":"claude-opus-5-5","accounts":["claude-a"]}]});
            r["mix"].as_array_mut().unwrap().push(impls);
        })
        .await;
        used(&p, 10.0).await;
        let tuning = Tuning {
            refill_files,
            ..Tuning::default()
        };
        let refiller = Refiller::new(Arc::new(Inbox), dispatch().landing);
        let hub = ctx.hub.as_ref();
        refiller.check(hub, &Kept::default(), tuning).await.unwrap();
        let mut sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
        let note = sent.find(|m| m.env.kind == "note.triage").unwrap();
        assert_eq!(
            note.body["refill"]["in_hand"],
            json!([{"issue":12,"pr":40,"files":files,"files_complete":whole}])
        );
    }
}
