//! Every open coordinator task has one `wait.v1` record under
//! `doc.coordinator.wait.task.<repo>.<issue>`, cleared when the task ends.
use super::*;
use hgl_ai_kit::{
    Clock,
    wait::{self, Debtor, Item, Then, Wait},
};

pub(crate) async fn wait_of(ctx: &Ctx, repo: &str, issue: u64) -> Option<Wait> {
    let target = Item::Task {
        repo: repo.into(),
        issue,
    };
    wait::list(ctx.hub.as_ref(), "coordinator", 32)
        .await
        .unwrap()
        .into_iter()
        .find(|w| w.item == target)
}

#[tokio::test]
async fn open_tasks_keep_one_wait_record_across_states_and_clear_on_end() {
    let (mut p, unit, ctx, mut m) = setup().await;
    room::roomy(&p, 1).await;
    inject(&p, &mut m);
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();

    // 1. State document behind -> `state-document`, owed by `state`.
    let doc = late_state::unwritten(&p, &m).await;
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    let w = wait_of(&ctx, "hgl-ai", 2385).await.unwrap();
    assert_eq!(w.on, "state-document");
    assert_eq!(
        w.owed_by,
        Debtor::Unit {
            name: "state".into(),
            host: None
        }
    );
    assert_eq!(w.then, Then::Alarm);

    // 2. State catches up -> assigned -> open task with no routing order (`unnamed`).
    late_state::written(&p, doc).await;
    let wake = late_state::woken(&p, &ctx).await;
    assert_eq!(d.handle(&ctx, &wake).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    let w = wait_of(&ctx, "hgl-ai", 2385).await.unwrap();
    assert_eq!(w.on, "unnamed");
    assert_eq!(w.then, Then::Alarm);

    // 3. Second task queued while pool is full -> `room`.
    let second = room::label(&p, &m, 10, ("hgl-ai", 77)).await;
    assert_eq!(d.handle(&ctx, &second).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    let w = wait_of(&ctx, "hgl-ai", 77).await.unwrap();
    assert_eq!(w.on, "room");
    assert_eq!(w.then, Then::Alarm);

    // 4. Third task held by an open question -> `owner-question`, owed by `Owner`.
    question::ask(&p, "q-0123abcd", Some("hgl-ai#88")).await;
    let third = room::label(&p, &m, 11, ("hgl-ai", 88)).await;
    assert_eq!(d.handle(&ctx, &third).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    let w = wait_of(&ctx, "hgl-ai", 88).await.unwrap();
    assert_eq!(w.on, "owner-question");
    assert_eq!(w.owed_by, Debtor::Owner);
    assert_eq!(w.then, Then::Alarm);

    // 5. First task closes -> its wait record is cleared, second task takes the slot.
    let closed = room::end(&m, 20, false);
    assert_eq!(d.handle(&ctx, &closed).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    assert_eq!(wait_of(&ctx, "hgl-ai", 2385).await, None);
    let w77 = wait_of(&ctx, "hgl-ai", 77).await.unwrap();
    assert_eq!(w77.on, "unnamed");
    assert!(wait_of(&ctx, "hgl-ai", 88).await.is_some());

    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn unanswered_bind_writes_a_retry_wait_with_its_next_try_time() {
    let (p, _unit, ctx, m) = setup().await;
    let d = dispatch();
    let (outcome, ()) = tokio::join!(d.handle(&ctx, &m), async {
        p.hub
            .until(|h| h.stored().iter().any(|s| s.subject == "req.bridge.bind"))
            .await;
        let request = p.hub.stored()[0].decode().unwrap();
        p.clock.set(request.env.until.unwrap());
    });
    assert_eq!(outcome, Handled::Done);
    assert_tasks_covered(&ctx).await;
    let w = wait_of(&ctx, "hgl-ai", 2385).await.unwrap();
    assert_eq!(w.on, "bind");
    assert_eq!(w.then, Then::Retry);
    assert_eq!(
        w.owed_by,
        Debtor::Unit {
            name: "bridge".into(),
            host: Some("host-a".into())
        }
    );
    assert!(w.until > p.clock.now());
}

#[tokio::test]
async fn declared_wait_records_expected_debtor() {
    let (mut p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();

    // Assign task 2385 and publish its bridge seat document.
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    let bind = bind_requests(&p)[0].body.clone();
    p.connect("bridge.host-a")
        .doc_create(
            IMPL_DOC,
            json!({
                "seat": bind["worker"],
                "repo": "hgl-ai",
                "issue": 2385,
                "bindings": [bind],
            }),
        )
        .await
        .unwrap();

    // Implementor declares a wait on an operator action -> `declared`, owed by Operator.
    let mut blocked = example("roles/evt.roles.blocked.v1.examples/ok/blocked.json");
    blocked["env"]["id"] = json!("blocked-declared-1");
    blocked["env"].as_object_mut().unwrap().remove("seat");
    blocked["env"]["seat_parts"] =
        json!({"kind": "worker", "role": "impl", "repo": "hgl-ai", "issue": 2385});
    blocked["env"]["about"] = json!({"repo": "hgl-ai", "issue": 2385});
    blocked["body"]["waits_for"] = json!([{"operator": "Sign the build account in."}]);
    let mut blocked =
        Message::decode(&serde_json::to_vec(&blocked).unwrap(), Place::new("EVT", 2)).unwrap();
    inject(&p, &mut blocked);
    assert_eq!(d.handle(&ctx, &blocked).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    let w = wait_of(&ctx, "hgl-ai", 2385).await.unwrap();
    assert_eq!(w.on, "declared");
    assert_eq!(w.owed_by, Debtor::Operator);
    assert_eq!(w.then, Then::Alarm);
    assert!(w.until > p.clock.now());

    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}
