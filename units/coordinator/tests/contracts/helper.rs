//! An ask for a helper whose role the mix lacks is refused to its asker (#4333).
use super::*;
use hgl_ai_kit::Seat;

const RUN: &str = "20261220-012000-cd0031";

/// The example's ask by this seat, on the labelled task.
fn asked(p: &Player, example_name: &str, seat: Option<Value>) -> Message {
    let input = example(&format!(
        "roles/evt.roles.asked.v1.examples/ok/{example_name}.json"
    ));
    let bytes = serde_json::to_vec(&input).unwrap();
    let mut m = Message::decode(&bytes, Place::new("EVT", 0)).unwrap();
    let about = m.env.about.as_mut().unwrap();
    about.repo = Some("hgl-ai".into());
    about.issue = Some(2385);
    if let Some(seat) = seat {
        m.env.seat = None;
        m.env.seat_parts = Some(serde_json::from_value::<Seat>(seat).unwrap().into());
    }
    inject(p, &mut m);
    m
}

fn worker() -> Option<Value> {
    Some(json!({"kind":"worker","role":"impl","repo":"hgl-ai","issue":2385}))
}

/// The mix has these roles alone.
async fn mix(p: &Player, roles: &[&str]) {
    revise(p, "rules", "doc.rules.rules", |r| {
        let models = r["mix"][0]["models"].clone();
        let row = |role: &&str| json!({"role":role,"class":"complex","models":models});
        r["mix"] = roles.iter().map(row).collect();
    })
    .await;
}

fn sent(p: &Player, kind: &str) -> Vec<Message> {
    let all = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    all.filter(|m| m.env.kind == kind).collect()
}

fn refusals(p: &Player) -> Vec<Message> {
    let mut all = sent(p, "evt.coordinator.decision");
    all.retain(|m| m.body["rule"] == "helper-not-in-mix");
    all
}

#[tokio::test]
async fn the_asker_is_told_once_and_at_once() {
    for (name, role, of, title, work) in [
        (
            "worker-debug-build-shaped-id",
            "debug",
            "debug",
            "debugger",
            "run",
        ),
        ("worker-tests", "test", "tests", "test writer", "build"),
    ] {
        // A row for the other helper serves this one not.
        let other = if role == "debug" { "test" } else { "debug" };
        let (mut p, unit, ctx, _) = setup().await;
        mix(&p, &["impl", other]).await;
        let m = asked(&p, name, worker());
        let before = ctx.hub.clock().now();
        for _ in 0..2 {
            assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
            assert_tasks_covered(&ctx).await;
        }
        assert_eq!(ctx.hub.clock().now(), before);

        let (said, notes) = (refusals(&p), sent(&p, "note.report"));
        assert_eq!((said.len(), notes.len()), (1, 1), "{role}");
        let reason = format!("the mix has no row with an account for the role {role}");
        assert_eq!(said[0].body["reason"], reason);
        assert_eq!(said[0].body["state"], "not-acted");
        assert_eq!(said[0].body["trigger"], m.place.seq);
        // What the bridge matches the wait by.
        let note = &notes[0];
        assert_eq!((note.env.v, note.env.sender.as_str()), (3, "coordinator"));
        assert_eq!(note.env.recipient(), m.env.from_seat());
        assert!(note.env.role.is_none() && note.env.from_seat().is_none());
        let about = note.env.about.as_ref().unwrap();
        assert_eq!(about.ask.as_ref(), Some(&m.env.id));
        assert_eq!(about.issue, Some(2385));
        assert_eq!(note.body["ask"], m.env.id);
        assert_eq!(note.body["of"], of);
        assert!(note.body[work].is_string());
        assert_eq!(note.body[work], m.body[work]);
        let text = note.body["text"].as_str().unwrap();
        assert!(text.contains(&format!("No {title} starts")), "{text}");
        assert!(text.contains(&reason), "{text}");
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_control_seat_is_told_too() {
    let (p, _, ctx, _) = setup().await;
    mix(&p, &["impl"]).await;
    let m = asked(&p, "debug-run", None);
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    let notes = sent(&p, "note.report");
    assert_eq!(notes.len(), 1);
    let name = m.env.seat.clone().unwrap();
    assert_eq!(notes[0].env.recipient(), Some(Seat::Control { name }));
}

/// The decision is out and the note is not. The rules change in between.
#[tokio::test]
async fn a_cut_refusal_is_finished_with_the_same_reason() {
    let (p, _, ctx, _) = setup().await;
    mix(&p, &["impl"]).await;
    let m = asked(&p, "worker-debug-build-shaped-id", worker());
    assert_eq!(m.body["run"], RUN);
    let mut d = dispatch();
    d.notes = Arc::new(Away);
    assert!(matches!(d.handle(&ctx, &m).await, Handled::Stuck(_)));
    assert_eq!((refusals(&p).len(), sent(&p, "note.report").len()), (1, 0));
    mix(&p, &["impl", "debug"]).await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    let (said, notes) = (refusals(&p), sent(&p, "note.report"));
    assert_eq!((said.len(), notes.len()), (1, 1));
    let reason = said[0].body["reason"].as_str().unwrap();
    assert!(notes[0].body["text"].as_str().unwrap().contains(reason));
}

/// The inbox cannot be reached.
struct Away;
#[async_trait::async_trait]
impl Notes for Away {
    async fn send(&self, _: &dyn Hub, _: &Seat, _: Draft) -> anyhow::Result<u64> {
        anyhow::bail!("the hub is away")
    }
}

#[tokio::test]
async fn an_ask_that_the_mix_can_serve_is_not_refused() {
    let (p, _, ctx, _) = setup().await;
    mix(&p, &["impl", "debug"]).await;
    let m = asked(&p, "worker-debug-build-shaped-id", worker());
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    assert!(refusals(&p).is_empty() && sent(&p, "note.report").is_empty());
}

#[tokio::test]
async fn an_ask_of_another_tasks_worker_is_refused_as_an_event() {
    let (p, _, ctx, _) = setup().await;
    mix(&p, &["impl"]).await;
    let other = json!({"kind":"worker","role":"impl","repo":"hgl-ai","issue":2386});
    let m = asked(&p, "worker-debug-build-shaped-id", Some(other));
    let outcome = dispatch().handle(&ctx, &m).await;
    assert!(matches!(outcome, Handled::Refused(_)), "{outcome:?}");
    assert_tasks_covered(&ctx).await;
    assert!(refusals(&p).is_empty() && sent(&p, "note.report").is_empty());
}

/// The task's class is known, so a row of another class does not serve it. Nor
/// does an offer without an account, whatever the class.
#[tokio::test]
async fn a_row_of_another_class_or_without_an_account_serves_nobody() {
    type Edit = fn(&mut Vec<Value>);
    let none: Edit = |rows| empty(&mut rows[1]);
    let other: Edit = |rows| rows[1]["class"] = json!("simple");
    let both: Edit = |rows| {
        let mut simple = rows[1].clone();
        simple["class"] = json!("simple");
        rows.push(simple);
        empty(&mut rows[1]);
    };
    let role = "the mix has no row with an account for the role debug";
    let class = format!("{role} and the class Complex");
    for (labelled, edit, want) in [
        (false, none, role),
        (true, none, role),
        (true, other, class.as_str()),
        (true, both, class.as_str()),
    ] {
        let (p, unit, ctx, label) = setup().await;
        let answering = p.answer_requests(&unit).await;
        if labelled {
            assert_eq!(dispatch().handle(&ctx, &label).await, Handled::Done);
            assert_tasks_covered(&ctx).await;
        }
        mix(&p, &["impl", "debug"]).await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            edit(r["mix"].as_array_mut().unwrap());
        })
        .await;
        let m = asked(&p, "worker-debug-build-shaped-id", worker());
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        assert_tasks_covered(&ctx).await;
        let (said, notes) = (refusals(&p), sent(&p, "note.report"));
        assert_eq!((said.len(), notes.len()), (1, 1), "{want}");
        assert_eq!(said[0].body["reason"], want);
        assert!(notes[0].body["text"].as_str().unwrap().contains(want));
        assert!(answering.findings().is_empty());
    }
}

/// Take the accounts of each offer of this row.
fn empty(row: &mut Value) {
    for offer in row["models"].as_array_mut().unwrap() {
        offer["accounts"] = json!([]);
    }
}

/// The settings alone make the difference: served, the same ask is refused.
#[tokio::test]
async fn an_ask_in_a_followed_repository_is_left_alone() {
    let (p, _, ctx, _) = setup().await;
    mix(&p, &["impl"]).await;
    let m = asked(&p, "worker-debug-build-shaped-id", worker());
    let follows = super::followed::follows();
    assert_eq!(follows.handle(&ctx, &m).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    assert!(refusals(&p).is_empty() && sent(&p, "note.report").is_empty());
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_tasks_covered(&ctx).await;
    assert_eq!((refusals(&p).len(), sent(&p, "note.report").len()), (1, 1));
}
