//! The worker seats that can send a Ready (#3092).
use super::*;

fn stamped(seq: u64, seat: Value, role: &str) -> Message {
    let mut m = pin_updater_ready(seq, HEAD, None);
    m.env.seat_parts = Some(serde_json::from_value(seat).unwrap());
    m.env.role = Some(role.into());
    m
}

fn worker(role: &str, repo: &str, issue: u64) -> Value {
    json!({"kind":"worker","role":role,"repo":repo,"issue":issue})
}

async fn refuse(ctx: &Ctx, m: &Message, reason: &str) {
    let handled = service().handle(ctx, m).await;
    assert!(
        matches!(&handled, Handled::Refused(why) if why.contains(reason)),
        "{:?} {:?}: {handled:?}",
        m.env.seat_parts,
        m.env.role
    );
}

#[tokio::test]
async fn each_writers_worker_seat_makes_its_pr_a_candidate() {
    for (seat, role) in [("impl", "implementor"), ("pin", "pin-updater")] {
        let (_p, _, ctx, _a) = answered().await;
        play(&ctx, &stamped(4, worker(seat, "demo", 12), role)).await;
        play(&ctx, &pr(5, "opened-with-files", HEAD, Some(12))).await;
        play(&ctx, &pr(6, "read", HEAD, None)).await;
        let candidate = one(&ctx).await.choice.unwrap();
        assert_eq!((candidate.pr, candidate.ready_at), (40, 4), "{seat}");
    }
}

#[tokio::test]
async fn a_ready_from_a_seat_that_does_not_fit_its_role_or_task_is_refused() {
    let (_p, _, ctx, _a) = answered().await;
    let topic = json!({"kind":"topic","name":"designer","repo":"demo","issue":12});
    for (seq, (seat, role, reason)) in (4..).zip([
        (worker("pin", "demo", 12), "implementor", "not a writer"),
        (worker("impl", "demo", 12), "pin-updater", "not a writer"),
        (worker("review", "demo", 12), "pin-updater", "not a writer"),
        (topic, "pin-updater", "not a writer"),
        (worker("pin", "demo", 13), "pin-updater", "another task"),
        (worker("pin", "other", 12), "pin-updater", "another task"),
    ]) {
        refuse(&ctx, &stamped(seq, seat, role), reason).await;
    }
    // Without its parts, a seat does not show that it is the pin worker's.
    let mut bare = pin_updater_ready(10, HEAD, None);
    bare.env.seat_parts = None;
    refuse(&ctx, &bare, "not an implementor").await;
    // The checks of the content are the implementor's.
    let mut short = pin_updater_ready(11, HEAD, None);
    short.env.about.as_mut().unwrap().head = Some(HEAD[..12].into());
    let mut branch = pin_updater_ready(12, HEAD, None);
    branch.body["branch"] = json!("");
    for m in [short, branch] {
        refuse(&ctx, &m, "invalid Ready").await;
    }
    assert!(inputs(&ctx).await.is_empty());
}
