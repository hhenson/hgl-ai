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

    // 1. State document behind -> `state-document`, owed by `state`, `Retry`.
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
    assert_eq!(w.then, Then::Retry);

    // 2. State catches up -> assigned -> open task with no routing order (`unnamed`).
    late_state::written(&p, doc).await;
    let wake = late_state::woken(&p, &ctx).await;
    assert_eq!(d.handle(&ctx, &wake).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    let w = wait_of(&ctx, "hgl-ai", 2385).await.unwrap();
    assert_eq!(w.on, "unnamed");
    assert_eq!(w.then, Then::Alarm);

    // 3. Second task queued while pool is full -> `room`, `Retry`.
    let second = room::label(&p, &m, 10, ("hgl-ai", 77)).await;
    assert_eq!(d.handle(&ctx, &second).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    let w = wait_of(&ctx, "hgl-ai", 77).await.unwrap();
    assert_eq!(w.on, "room");
    assert_eq!(w.then, Then::Retry);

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

fn wait_agains(p: &Player) -> Vec<Message> {
    p.hub
        .stored()
        .into_iter()
        .map(|s| s.decode().unwrap())
        .filter(|m| m.env.kind == "evt.coordinator.decision" && m.body["rule"] == "wait-again")
        .collect()
}

fn non_wait_decisions(p: &Player) -> Vec<(String, Value)> {
    p.hub
        .stored()
        .into_iter()
        .map(|s| s.decode().unwrap())
        .filter(|m| m.env.kind == "evt.coordinator.decision" && m.body["rule"] != "wait-again")
        .map(|m| (m.env.id, m.body))
        .collect()
}

#[tokio::test]
async fn a_task_parked_twice_at_one_place_is_routed_again_with_equal_other_decisions() {
    use futures::FutureExt;

    let (mut p, unit, ctx, mut m) = setup().await;
    room::roomy(&p, 1).await;
    // Configure coordinator.wait_look_seconds via doc.rules.rules.
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["coordinator"] = json!({"wait_look_seconds": 60});
    })
    .await;
    inject(&p, &mut m);
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();

    // First task takes the single slot.
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    assert_eq!(room::assigned(&p), [2385]);

    // Second task parks on `room` with `Then::Retry` and `until = t0 + 60s`.
    let second = room::label(&p, &m, 10, ("hgl-ai", 77)).await;
    assert_eq!(d.handle(&ctx, &second).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    let t0 = p.clock.now();
    let w0 = wait_of(&ctx, "hgl-ai", 77).await.unwrap();
    assert_eq!(w0.on, "room");
    assert_eq!(w0.then, Then::Retry);
    assert_eq!(w0.since, t0);
    assert_eq!(w0.until, t0 + chrono::Duration::seconds(60));
    assert_eq!(w0.tries, 0);

    let decisions_before = non_wait_decisions(&p);
    let mut watch = Box::pin(hgl_ai_coordinator::watch(
        ctx.hub.clone(),
        Live::default(),
        Default::default(),
    ));
    assert!(watch.as_mut().now_or_never().is_none());
    assert!(wait_agains(&p).is_empty());

    // Parked twice at the same place: each `until` wakes task 77 with a new
    // `wait-<until>-<scope>` id, routes it again, advances `until`, bumps
    // `tries`, keeps `since`, and leaves all other decisions equal.
    let mut prev_until = w0.until;
    for expected_tries in [1u32, 2u32] {
        p.clock.set(prev_until);
        assert!(watch.as_mut().now_or_never().is_none());
        let wakes = wait_agains(&p);
        assert_eq!(wakes.len(), expected_tries as usize);
        let wake = wakes.last().unwrap().clone();
        assert_eq!(
            wake.env.about.as_ref().and_then(|a| a.issue),
            Some(77),
            "{wake:?}"
        );
        assert!(
            wake.env.id.starts_with(&format!(
                "wait-{}-",
                hgl_ai_kit::clock::utc_stamp(prev_until)
            )),
            "{}",
            wake.env.id
        );

        let _ = d.kept.take_judged();
        assert_eq!(d.handle(&ctx, &wake).await, Handled::Done);
        assert_tasks_covered(&ctx).await;
        assert!(d.kept.take_judged().routed >= 1);
        assert_eq!(non_wait_decisions(&p), decisions_before);

        let w = wait_of(&ctx, "hgl-ai", 77).await.unwrap();
        assert_eq!(w.on, "room");
        assert_eq!(w.then, Then::Retry);
        assert_eq!(w.since, t0);
        assert_eq!(w.tries, expected_tries);
        assert_eq!(w.until, prev_until + chrono::Duration::seconds(60));
        prev_until = w.until;

        // Watcher sees the updated document after `accounts_look_seconds` and
        // schedules the next `until` without duplicating a wake early.
        p.clock.advance(chrono::Duration::seconds(
            hgl_ai_coordinator::Tuning::default().accounts_look_seconds as i64,
        ));
        assert!(watch.as_mut().now_or_never().is_none());
        assert_eq!(wait_agains(&p).len(), expected_tries as usize);
    }

    // Room opens without sending `evt.rules.changed`: the next `wait-again`
    // wakes task 77 and assigns it.
    room::roomy(&p, 2).await;
    p.clock.set(prev_until);
    tokio::select! {
        never = &mut watch => match never {},
        () = p.hub.until(|_| wait_agains(&p).len() >= 3) => (),
    }
    let wakes = wait_agains(&p);
    assert_eq!(wakes.len(), 3);
    assert_eq!(d.handle(&ctx, &wakes[2]).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    assert_eq!(room::assigned(&p), [2385, 77]);

    // Redelivering an earlier wake is idempotent.
    let decisions_after = non_wait_decisions(&p);
    assert_eq!(d.handle(&ctx, &wakes[2]).await, Handled::Done);
    assert_eq!(non_wait_decisions(&p), decisions_after);
    assert_eq!(room::assigned(&p), [2385, 77]);

    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn an_alarm_wait_is_not_woken_when_its_until_passes() {
    use futures::FutureExt;

    let (p, unit, ctx, m) = setup().await;
    room::roomy(&p, 2).await;
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();

    // Open owner question -> `owner-question` (`Then::Alarm`).
    question::ask(&p, "q-0123abcd", Some("hgl-ai#88")).await;
    let held = room::label(&p, &m, 11, ("hgl-ai", 88)).await;
    assert_eq!(d.handle(&ctx, &held).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    let w = wait_of(&ctx, "hgl-ai", 88).await.unwrap();
    assert_eq!(w.on, "owner-question");
    assert_eq!(w.then, Then::Alarm);

    let mut watch = Box::pin(hgl_ai_coordinator::watch(
        ctx.hub.clone(),
        Live::default(),
        Default::default(),
    ));
    p.clock.set(w.until + chrono::Duration::seconds(60));
    assert!(watch.as_mut().now_or_never().is_none());
    assert!(wait_agains(&p).is_empty());
    assert!(answering.findings().is_empty());
}
