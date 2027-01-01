//! The deputy answers the owner. Its turns are read and change no task.
use super::{
    regressions::{joined, next_writer, topic},
    *,
};

fn deputy() -> [Message; 3] {
    [
        event("bridge/evt.bridge.turn.v2.examples/ok/started-deputy", 101),
        event("bridge/evt.bridge.turn.v2.examples/ok/ended-deputy", 102),
        event("bridge/evt.bridge.seat.v1.examples/ok/idle-deputy", 103),
    ]
}

/// A turn on a thread about this task: the bridge copies the task into it.
fn about_the_task() -> [Message; 2] {
    let [mut start, mut end, _] = deputy();
    for (m, seq) in [(&mut start, 104), (&mut end, 105)] {
        m.env.id = format!("event-{seq}");
        m.place.seq = seq;
        m.env.about = Some(hgl_ai_kit::About {
            repo: Some("demo".into()),
            issue: Some(12),
            ..Default::default()
        });
        m.body["id"] = json!("20261223T160000Z-host-a-deputy-2-1");
        m.body["task"] = json!({"repo":"demo","issue":12});
    }
    [start, end]
}

/// What a review step can change: the task's row, and what was sent.
async fn state(p: &Player, ctx: &Ctx) -> (Value, u64, usize) {
    let doc = ctx.hub.doc_get("doc.coordinator.pool").await.unwrap();
    let doc = doc.unwrap();
    (doc.value, doc.revision.0, p.hub.sent_calls().len())
}

/// The step without the part of each decision's ID that is new each time.
fn decided(step: &ReviewDecision) -> Value {
    let mut step = json!(step);
    assert!(step["mark"].is_string(), "{step}");
    step["mark"].take();
    if let Some(old) = step["supersedes"].as_str() {
        let parts = old.split('-').filter(|part| part.len() != 16);
        step["supersedes"] = json!(parts.collect::<Vec<_>>());
    }
    step
}

/// A second push of a task under way, from its comparison to its Ready.
async fn second_push(beside: bool) -> (Vec<Value>, Vec<(String, Value, Value)>) {
    let (p, ctx, _a) = joined().await;
    let mut push = pr(7, "synchronized-with-files", NEXT, None);
    push.body["whole"] = json!(true);
    let mut steps = Vec::new();
    for m in [
        push,
        pr(8, "read", NEXT, None),
        pr(9, "unlabelled", NEXT, None),
        next_writer(10),
        ready(11, NEXT, None),
    ] {
        if beside {
            let before = state(&p, &ctx).await;
            for turn in deputy().into_iter().chain(about_the_task()) {
                play(&ctx, &turn).await;
                assert_eq!(state(&p, &ctx).await, before, "{}", turn.env.id);
            }
        }
        play(&ctx, &m).await;
        steps.push(decided(&one(&ctx).await));
    }
    // A request's own ID is new each time, so compare what was decided.
    let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    let sent = sent.map(|m| (m.env.kind, m.body["action"].clone(), m.body["rule"].clone()));
    (steps, sent.collect())
}

#[tokio::test]
async fn a_task_is_decided_beside_the_deputy_as_without_it() {
    let alone = second_push(false).await;
    assert_eq!(alone.0.last().unwrap()["choice"]["Ok"]["head"], NEXT);
    assert_eq!(second_push(true).await, alone);
}

#[tokio::test]
async fn a_deputy_named_as_a_writer_is_refused() {
    let of_task = json!({"kind":"topic","name":"deputy","repo":"demo","issue":12});
    let control = json!({"kind":"control","name":"deputy"});
    for (seat, role, accepted) in [
        // The same turn of another control role is a writer's.
        (&of_task, "designer", true),
        (&of_task, "deputy", false),
        (&control, "deputy", false),
    ] {
        let (_p, ctx, _a) = joined().await;
        let mut end = writer(7);
        end.body["id"] = json!("20261220T090000Z-deputy");
        end.body["seat"] = seat.clone();
        end.body["role"] = json!(role);
        end.body["start_head"] = json!(HEAD);
        play(&ctx, &end).await;
        let choice = one(&ctx).await.choice;
        assert_eq!(choice.is_ok(), accepted, "{seat} {role}");
        if let Err(why) = choice {
            assert!(why.contains("conflicting writer seat and role"), "{why}");
        }
    }
}

#[tokio::test]
async fn a_deputy_can_neither_write_without_a_task_nor_send_a_ready() {
    let (p, ctx, _a) = joined().await;
    let before = state(&p, &ctx).await;
    let [_, mut end, _] = deputy();
    end.body["can_write"] = json!(true);
    for m in [end, topic(8, "deputy")] {
        assert!(
            matches!(service().handle(&ctx, &m).await, Handled::Refused(_)),
            "{}",
            m.env.kind
        );
    }
    assert_eq!(state(&p, &ctx).await, before);
}
