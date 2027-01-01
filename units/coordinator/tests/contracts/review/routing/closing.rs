//! One landing or one confirmed closure ends a task, once, for every seat.
use super::*;

pub(super) fn landed(seq: u64, issue: Option<u64>, pr: Option<u64>) -> Message {
    let mut m = event("lander/evt.lander.landed.v1.examples/ok/by-rules", seq);
    let a = m.env.about.as_mut().unwrap();
    a.repo = Some("demo".into());
    a.issue = issue;
    a.pr = pr;
    a.head = Some(HEAD.into());
    m
}

pub(super) fn issue(seq: u64, kind: &str) -> Message {
    issue_of(seq, 12, kind)
}

pub(super) fn issue_of(seq: u64, number: u64, kind: &str) -> Message {
    let mut m = event("forge/evt.forge.issue.v1.examples/ok/labelled", seq);
    m.env.about.as_mut().unwrap().repo = Some("demo".into());
    m.body = json!({"kind":kind,"number":number});
    if kind == "issue-closed" {
        m.body["closed_at"] = json!("2026-12-20T09:00:00Z");
    }
    m
}

pub(super) fn pull(seq: u64, number: u64, kind: &str) -> Message {
    let mut m = pr(seq, "merged", HEAD, None);
    m.env.about.as_mut().unwrap().pr = Some(number);
    match kind {
        "pull-request-closed" => {
            m.body = json!({"kind":kind,"closed_at":"2026-12-20T09:00:00Z"});
        }
        "pull-request-opened" => m.body = json!({"kind":kind}),
        _ => (),
    }
    m
}

fn worker(role: &str, repo: &str, issue: u64) -> Value {
    json!({"kind":"worker","role":role,"repo":repo,"issue":issue})
}

fn topic(name: &str, repo: &str, issue: u64) -> Value {
    json!({"kind":"topic","name":name,"repo":repo,"issue":issue})
}

fn key(seat: &Value) -> String {
    let seat: Seat = serde_json::from_value(seat.clone()).unwrap();
    seat.key().unwrap()
}

async fn seat(p: &Player, seat: Value, edit: impl FnOnce(&mut Value)) {
    let mut doc = json!({"seat":seat,"repo":seat["repo"],"issue":seat["issue"],
        "bindings":[{"number":1,"host":"host-b","account":"claude-b",
            "model":"claude-opus-5-5","level":"full"}]});
    edit(&mut doc);
    let key = format!("doc.bridge.seat.{}", key(&seat));
    p.connect("bridge.host-b")
        .doc_create(&key, doc)
        .await
        .unwrap();
}

/// The task's own seats: each worker role that this case uses and a topic.
fn own() -> Vec<Value> {
    let mut seats: Vec<_> = ["impl", "review", "review-final", "debug", "test"]
        .map(|role| worker(role, "demo", 12))
        .into();
    seats.push(topic("arch", "demo", 12));
    seats
}

async fn seats(p: &Player) {
    // The setup has bound the implementor.
    for s in own().split_off(1) {
        seat(p, s, |_| ()).await;
    }
    // Same names on other work, and seats that hold nothing any more.
    seat(p, worker("impl", "demo", 13), |_| ()).await;
    seat(p, worker("impl", "other", 12), |_| ()).await;
    seat(p, topic("arch", "demo", 13), |_| ()).await;
    seat(p, topic("designer", "demo", 12), |d| {
        d["cleared"] = json!(true)
    })
    .await;
    seat(p, worker("review-extra", "demo", 12), |d| {
        d["bindings"][0]["void"] = json!(true)
    })
    .await;
}

/// The recipients of one kind of note, sorted.
fn told(p: &Player, kind: &str) -> Vec<String> {
    let mut keys: Vec<_> = all(p, kind)
        .iter()
        .map(|m| m.env.recipient().unwrap().key().unwrap())
        .collect();
    keys.sort();
    keys
}

fn sorted(seats: &[Value]) -> Vec<String> {
    let mut keys: Vec<_> = seats.iter().map(key).collect();
    keys.sort();
    keys
}

async fn ended(ctx: &Ctx) -> bool {
    let pool = ctx.hub.doc_get("doc.coordinator.pool").await.unwrap();
    let row = &pool.unwrap().value["row"];
    assert_eq!(row["task"], json!({"repo":"demo","issue":12}));
    row["work"]["ended"] == true
}

fn wait(p: &Player) -> String {
    decisions(p, "park").pop().unwrap().body["reason"]
        .as_str()
        .unwrap()
        .into()
}

#[tokio::test]
async fn a_landing_tells_each_seat_of_the_task_once_and_no_other() {
    let (mut p, unit, ctx, _) = setup_route(19, true, false).await;
    seats(&p).await;
    let m = landed(20, Some(12), Some(40));
    play(&ctx, &m).await;
    assert!(ended(&ctx).await);
    assert_eq!(told(&p, "note.landed"), sorted(&own()));
    let end = decisions(&p, "landed");
    assert_eq!(end.len(), 1);
    assert_eq!(end[0].body["to"], Value::Null);
    for note in all(&p, "note.landed") {
        assert_eq!(note.body["base"], m.body["merge"]["merge_commit"]);
        let about = note.env.about.as_ref().unwrap();
        assert_eq!((about.issue, about.pr), (Some(12), Some(40)));
        assert_eq!(about.head.as_deref(), Some(HEAD));
        assert_eq!(about.step.as_ref(), Some(&end[0].env.id));
    }
    // The same landing again, the issue that it closes, and old events.
    let calls = p.hub.sent_calls();
    for late in [
        m,
        issue(21, "issue-closed"),
        pull(22, 40, "pull-request-merged"),
        landed(23, Some(12), Some(40)),
        ready(7, HEAD, Some(40)),
        writer(8),
    ] {
        play(&ctx, &late).await;
    }
    assert_eq!(p.hub.sent_calls(), calls);
    assert!(all(&p, "note.closed").is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// An inbox that takes `left` notes and then is away once.
struct Away {
    left: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl Notes for Away {
    async fn send(&self, hub: &dyn Hub, seat: &Seat, note: Draft) -> anyhow::Result<u64> {
        use std::sync::atomic::Ordering::SeqCst;
        if self.left.load(SeqCst) == 0 {
            return CutDelivery.send(hub, seat, note).await;
        }
        self.left.fetch_sub(1, SeqCst);
        Inbox.send(hub, seat, note).await
    }
}

#[tokio::test]
async fn a_cut_after_any_write_of_the_end_repeats_no_note() {
    let notes = own().len();
    // The end itself, its decision, then one record for each note.
    let mut cuts: Vec<_> = (0..=notes + 1)
        .map(|n| ("doc.coordinator.pool", n))
        .collect();
    cuts.push(("evt.coordinator.decision", 0));
    cuts.extend((0..notes).map(|n| ("note", n)));
    for (point, after) in cuts {
        let (p, _, ctx, _) = setup_route(19, true, false).await;
        seats(&p).await;
        let mut d = service();
        if point == "note" {
            d.notes = Arc::new(Away { left: after.into() });
        } else {
            p.hub.cut(point, after);
        }
        let m = landed(20, Some(12), Some(40));
        let first = d.handle(&ctx, &m).await;
        assert!(matches!(first, Handled::Stuck(_)), "{point} {after}");
        // From the first save on, the task holds nothing.
        assert_eq!(
            ended(&ctx).await,
            (point, after) != ("doc.coordinator.pool", 0),
            "{point} {after}"
        );
        play(&ctx, &m).await;
        play(&ctx, &m).await;
        assert_eq!(told(&p, "note.landed"), sorted(&own()), "{point} {after}");
        assert_eq!(decisions(&p, "landed").len(), 1);
    }
}

#[tokio::test]
async fn a_merge_waits_for_the_landers_record_in_any_order() {
    for order in [
        ["pull-request-merged", "issue-closed"],
        ["issue-closed", "pull-request-merged"],
        // A forge may state the close and the merge of one PR.
        ["pull-request-closed", "pull-request-merged"],
    ] {
        let (p, _, ctx, m) = setup_route(19, true, false).await;
        for (i, kind) in order.into_iter().enumerate() {
            let seq = 20 + i as u64;
            let event = if kind == "issue-closed" {
                issue(seq, kind)
            } else {
                pull(seq, 40, kind)
            };
            play(&ctx, &event).await;
            assert!(!ended(&ctx).await, "{order:?}");
        }
        play(&ctx, &m).await;
        assert!(wait(&p).contains("lander's record"), "{}", wait(&p));
        play(&ctx, &landed(25, Some(12), Some(40))).await;
        assert!(ended(&ctx).await);
        assert_eq!(told(&p, "note.landed").len(), 1);
        assert!(all(&p, "note.closed").is_empty());
    }
}

async fn close_by_word(ctx: &Ctx, id: &str) -> hgl_ai_kit::way::WayOutcome {
    let mut ask = crate::step::request(id, 12, json!({"step":"closed"}));
    ask.body["item"]["repo"] = json!("demo");
    let ov = serde_json::from_value(ask.body.clone()).unwrap();
    service().way(ctx, &ask, &ov).await
}

/// With a cut, the same request finishes what its first try began (#4308).
#[tokio::test]
async fn the_operator_ends_a_task_whose_merge_has_no_record_once() {
    for cut in [
        None,
        Some(("doc.coordinator.pool", 0)),
        Some(("doc.coordinator.pool", 1)),
        Some(("doc.coordinator.pool", 2)),
        Some(("evt.coordinator.decision", 0)),
        Some(("evt.coordinator.decision", 1)),
    ] {
        let (mut p, unit, ctx, _) = setup_route(19, true, false).await;
        seats(&p).await;
        play(&ctx, &pull(20, 40, "pull-request-merged")).await;
        play(&ctx, &issue(21, "issue-closed")).await;
        assert!(!ended(&ctx).await);
        // What it waits for names the way past it.
        let why = wait(&p);
        assert!(why.contains("override step REPO#N closed"), "{why}");
        if let Some((point, after)) = cut {
            p.hub.cut(point, after);
        }
        let aside = crate::step::set_aside(close_by_word(&ctx, "ov-1").await);
        assert_eq!(aside, ["the lander has no record of the merge of #40"]);
        assert!(ended(&ctx).await, "{cut:?}");
        assert_eq!(told(&p, "note.closed"), sorted(&own()), "{cut:?}");
        assert!(all(&p, "note.landed").is_empty());
        let closed = decisions(&p, "closed");
        assert_eq!(closed.len(), 1, "{cut:?}");
        assert_eq!(closed[0].body["state"], "applied");
        assert!(closed[0].body.get("trigger_evt_created").is_none());
        assert_eq!(closed[0].body["override"], json!({"request":"ov-1"}));

        // The lander records it after all: that corrects the end, and no seat
        // hears of it twice.
        play(&ctx, &landed(25, Some(12), Some(40))).await;
        let landed = decisions(&p, "landed");
        assert_eq!(landed.len(), 1, "{cut:?}");
        let evt = ctx.hub.stream_state("evt.forge.pr").await.unwrap();
        assert_eq!(landed[0].body["trigger_evt_created"], json!(evt.created));
        assert_eq!(landed[0].body["supersedes"], closed[0].env.id);
        assert_eq!(landed[0].body["rule"], "task-end");
        assert_eq!(told(&p, "note.closed"), sorted(&own()), "{cut:?}");
        assert!(all(&p, "note.landed").is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// The coordinator stopped between the save of a review step and its decision.
/// The operator's `closed` comes before the event is given again (#4435).
#[tokio::test]
async fn the_operators_end_supersedes_only_decisions_on_record() {
    let (mut p, unit, ctx, _) = setup_route(19, true, false).await;
    play(&ctx, &pull(20, 40, "pull-request-merged")).await;
    let shut = issue(21, "issue-closed");
    p.hub.cut("evt.coordinator.decision", 0);
    let first = service().handle(&ctx, &shut).await;
    assert!(matches!(first, Handled::Stuck(_)), "{first:?}");
    assert_eq!(one(&ctx).await.trigger, 21);
    let owed = |p: &Player| {
        let mut said = all(p, "evt.coordinator.decision").into_iter();
        said.find(|m| m.env.id.starts_with("inputs-21-"))
    };
    assert!(owed(&p).is_none());

    crate::step::set_aside(close_by_word(&ctx, "ov-1").await);
    assert!(ended(&ctx).await);
    let said = all(&p, "evt.coordinator.decision");
    let owed = owed(&p).expect("the review decision is on record");
    let end = said.iter().find(|m| m.body["supersedes"] == owed.env.id);
    let end = end.expect("the end replaces the review decision");
    let owed = owed.place.seq;
    assert!(owed < end.place.seq);
    // The event given again adds nothing.
    play(&ctx, &shut).await;
    assert_eq!(all(&p, "evt.coordinator.decision").len(), said.len());
    assert_eq!(decisions(&p, "closed").len(), 1);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn an_issue_closed_with_no_landing_ends_once_its_pr_is_closed() {
    for pull_first in [true, false] {
        let (mut p, unit, ctx, _) = setup_route(19, true, false).await;
        seats(&p).await;
        let (first, second) = if pull_first {
            (
                pull(20, 40, "pull-request-closed"),
                issue(21, "issue-closed"),
            )
        } else {
            (
                issue(20, "issue-closed"),
                pull(21, 40, "pull-request-closed"),
            )
        };
        play(&ctx, &first).await;
        assert!(!ended(&ctx).await);
        assert!(told(&p, "note.closed").is_empty());
        if !pull_first {
            // One decision names the wait and the PR to close or land.
            play(&ctx, &first).await;
            let waits: Vec<_> = decisions(&p, "park")
                .into_iter()
                .filter(|d| d.body["reason"].as_str().unwrap().contains("issue closed"))
                .collect();
            assert_eq!(waits.len(), 1);
            assert_eq!(waits[0].env.about.as_ref().unwrap().pr, Some(40));
        }
        play(&ctx, &second).await;
        play(&ctx, &first).await;
        play(&ctx, &second).await;
        assert!(ended(&ctx).await);
        assert_eq!(told(&p, "note.closed"), sorted(&own()));
        assert!(all(&p, "note.landed").is_empty());
        assert!(
            all(&p, "note.closed")
                .iter()
                .all(|m| m.body.get("base").is_none())
        );
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_superseded_pr_does_not_end_the_task_and_its_successor_lands() {
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    play(&ctx, &pull(20, 40, "pull-request-closed")).await;
    assert!(!ended(&ctx).await);
    let mut next = pr(21, "opened-with-files", NEXT, Some(12));
    next.env.about.as_mut().unwrap().pr = Some(41);
    play(&ctx, &next).await;
    let mut again = ready(22, NEXT, Some(41));
    again.env.about.as_mut().unwrap().issue = Some(12);
    play(&ctx, &again).await;
    let row = one(&ctx).await;
    assert_eq!(row.pr, Some(41));
    // What is still to come of the old PR changes nothing.
    play(&ctx, &pull(23, 40, "pull-request-closed")).await;
    play(&ctx, &issue(24, "issue-closed")).await;
    assert!(!ended(&ctx).await);
    let other = service()
        .handle(&ctx, &landed(25, Some(12), Some(77)))
        .await;
    assert!(matches!(other, Handled::Refused(_)), "{other:?}");
    assert!(!ended(&ctx).await);
    let mut own = landed(26, Some(12), Some(41));
    own.env.about.as_mut().unwrap().head = Some(NEXT.into());
    play(&ctx, &own).await;
    assert!(ended(&ctx).await);
    assert_eq!(told(&p, "note.landed").len(), 1);
}

#[tokio::test]
async fn a_landing_by_hand_ends_the_task_that_its_pr_was_proved_for() {
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    // Nothing binds this PR to a task.
    play(&ctx, &landed(20, None, Some(77))).await;
    // The record names a task other than the PR's.
    let wrong = service()
        .handle(&ctx, &landed(21, Some(13), Some(40)))
        .await;
    assert!(matches!(wrong, Handled::Refused(_)), "{wrong:?}");
    assert!(!ended(&ctx).await);
    play(&ctx, &landed(22, None, Some(40))).await;
    assert!(ended(&ctx).await);
    assert_eq!(told(&p, "note.landed").len(), 1);
}

#[tokio::test]
async fn a_reopened_issue_starts_a_new_lifetime_that_old_events_cannot_end() {
    let (mut p, unit, ctx, _) = setup_route(19, true, false).await;
    play(&ctx, &pull(20, 40, "pull-request-closed")).await;
    let closed = issue(21, "issue-closed");
    play(&ctx, &closed).await;
    assert!(ended(&ctx).await);
    // An older opening, delivered late, reopens nothing.
    play(&ctx, &issue(19, "issue-opened")).await;
    assert!(ended(&ctx).await);
    let opened = issue(30, "issue-opened");
    play(&ctx, &opened).await;
    assert!(!ended(&ctx).await);
    for old in [
        closed,
        pull(31, 40, "pull-request-closed"),
        landed(32, Some(12), Some(40)),
        opened,
    ] {
        play(&ctx, &old).await;
        assert!(!ended(&ctx).await);
    }
    play(&ctx, &issue(33, "issue-closed")).await;
    assert!(ended(&ctx).await);
    // One note for each lifetime, each with its own record.
    let notes = all(&p, "note.closed");
    assert_eq!(notes.len(), 2);
    assert_ne!(notes[0].env.id, notes[1].env.id);
    assert_eq!(decisions(&p, "closed").len(), 2);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// Wait for the nth bind request.
async fn asked(p: &Player, n: usize) {
    p.hub
        .until(|h| {
            let binds = h.stored().into_iter().map(|s| s.decode().unwrap().env.kind);
            binds.filter(|k| k == "req.bridge.bind").count() == n
        })
        .await;
}

/// Ask for a review whose bind gets no answer. Gives the request.
async fn unanswered(p: &Player, ctx: &Ctx, m: &Message) -> Message {
    unanswered_at(p, ctx, m, 1).await
}

async fn unanswered_at(p: &Player, ctx: &Ctx, m: &Message, n: usize) -> Message {
    let d = service();
    let (outcome, request) = tokio::join!(d.handle(ctx, m), async {
        asked(p, n).await;
        let request = all(p, "req.bridge.bind").pop().unwrap();
        p.clock.set(request.env.until.unwrap());
        request
    });
    assert_eq!(outcome, Handled::Done);
    request
}

#[tokio::test]
async fn an_outstanding_bind_is_voided_or_its_late_worker_is_told() {
    for voided in [true, false] {
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        let request = unanswered(&p, &ctx, &m).await;
        let bound = request.body["worker"].clone();
        let end = landed(20, Some(12), Some(40));
        let d = service();
        let (outcome, ()) = tokio::join!(d.handle(&ctx, &end), async {
            asked(&p, 2).await;
            let fence = all(&p, "req.bridge.bind").pop().unwrap();
            assert_eq!(fence.body["void"], true);
            assert_eq!(fence.body["number"], request.body["number"]);
            // The place in N does not wait for this answer.
            assert!(ended(&ctx).await);
            if voided {
                seat(&p, bound.clone(), |d| {
                    d["bindings"] = json!([]);
                    d["voided"] = json!([request.body["number"]]);
                })
                .await;
            }
            p.clock.set(fence.env.until.unwrap());
        });
        assert_eq!(outcome, Handled::Done);
        if voided {
            let answering = p.answer_requests(&unit).await;
            play(&ctx, &end).await;
            assert_eq!(told(&p, "note.landed"), [key(&own()[0])]);
            let sent = p.hub.sent_calls();
            play(&ctx, &end).await;
            assert_eq!(p.hub.sent_calls(), sent);
            assert!(answering.findings().is_empty());
            continue;
        }
        // The bridge comes back and writes the binding it was asked for.
        bridge_wrote(&p, &request).await;
        let mut wrote = effort(30, "high");
        wrote.body["seat"] = bound.clone();
        play(&ctx, &wrote).await;
        play(&ctx, &wrote).await;
        assert_eq!(told(&p, "note.landed"), sorted(&[own()[0].clone(), bound]));
    }
}

#[tokio::test]
async fn a_seat_bound_after_the_end_is_told_and_a_reopening_waits_for_it() {
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    play(&ctx, &landed(20, Some(12), Some(40))).await;
    assert_eq!(told(&p, "note.landed"), [key(&own()[0])]);
    for (seq, s) in [
        (21, worker("debug", "demo", 12)),
        (22, topic("arch", "demo", 12)),
    ] {
        seat(&p, s.clone(), |_| ()).await;
        let mut bound = event("bridge/evt.bridge.seat.v1.examples/ok/bound", seq);
        bound.body["seat"] = s.clone();
        play(&ctx, &bound).await;
        play(&ctx, &bound).await;
        assert!(told(&p, "note.landed").contains(&key(&s)));
    }
    assert_eq!(told(&p, "note.landed").len(), 3);
    p.hub.cut("doc.coordinator.pool", 0);
    let opened = issue(30, "issue-opened");
    assert!(matches!(
        service().handle(&ctx, &opened).await,
        Handled::Stuck(_)
    ));
    assert!(ended(&ctx).await);
    play(&ctx, &opened).await;
    assert!(!ended(&ctx).await);
    assert_eq!(told(&p, "note.landed").len(), 3);
}

#[tokio::test]
async fn an_implementor_bound_after_its_issue_closed_is_told() {
    let (p, _, ctx, labelled) = setup().await;
    let request = unanswered(&p, &ctx, &labelled).await;
    let impl_ = request.body["worker"].clone();
    let mut close = labelled.clone();
    close.place.seq = 20;
    close.env.id.push('c');
    close.body = issue(20, "issue-closed").body;
    close.body["number"] = labelled.body["number"].clone();
    let d = service();
    let (outcome, ()) = tokio::join!(d.handle(&ctx, &close), async {
        asked(&p, 2).await;
        let fence = all(&p, "req.bridge.bind").pop().unwrap();
        assert_eq!(fence.body["void"], true);
        assert_eq!(fence.body["step"], request.body["step"]);
        p.clock.set(fence.env.until.unwrap());
    });
    assert_eq!(outcome, Handled::Done);
    assert!(all(&p, "note.closed").is_empty());
    bridge_wrote(&p, &request).await;
    let mut wrote = event("bridge/evt.bridge.seat.v1.examples/ok/bound", 30);
    wrote.body["seat"] = impl_.clone();
    wrote.body["task"] = json!({"repo":impl_["repo"],"issue":impl_["issue"]});
    play(&ctx, &wrote).await;
    play(&ctx, &wrote).await;
    assert_eq!(told(&p, "note.closed"), [key(&impl_)]);
    assert!(all(&p, "note.assign").is_empty());
}

#[tokio::test]
async fn a_reopening_before_the_pr_ends_goes_on_in_the_same_lifetime() {
    let (p, _, ctx, m) = setup_route(19, true, false).await;
    let answering = p
        .answer_requests(&UnitToml::load(&manifest()).unwrap())
        .await;
    play(&ctx, &issue(20, "issue-closed")).await;
    let ready = ready(21, HEAD, Some(40));
    play(&ctx, &ready).await;
    assert!(asks(&p).is_empty(), "a closed issue asks for no review");
    play(&ctx, &issue(22, "issue-opened")).await;
    play(&ctx, &issue(20, "issue-closed")).await;
    assert_eq!(asks(&p).len(), 1);
    let bind = all(&p, "req.bridge.bind").pop().unwrap();
    assert!(bind.body.get("life").is_none(), "no life ended");
    assert!(!ended(&ctx).await);
    play(&ctx, &m).await;
    play(&ctx, &landed(25, Some(12), Some(40))).await;
    let both = [worker("impl", "demo", 12), worker("review", "demo", 12)];
    assert_eq!(told(&p, "note.landed"), sorted(&both));
    assert!(all(&p, "note.closed").is_empty());
    assert!(answering.findings().is_empty());
}

/// A task with a worker whose issue was closed. Gives the worker, and what
/// makes a later event of the issue.
async fn taken_back(
    p: &Player,
    ctx: &Ctx,
    labelled: &Message,
) -> (Value, impl Fn(u64, &str) -> Message) {
    play(ctx, labelled).await;
    let request = all(p, "req.bridge.bind").pop().unwrap();
    assert_eq!(request.body["number"], 1);
    assert!(request.body.get("again").is_none());
    assert!(request.body.get("life").is_none());
    bridge_wrote(p, &request).await;
    let impl_ = request.body["worker"].clone();
    let first = labelled.clone();
    let at = move |seq, kind: &str| {
        let mut m = first.clone();
        m.place.seq = seq;
        m.env.id = format!("event-{seq}");
        if kind != "labelled" {
            m.body = issue(seq, kind).body;
            m.body["number"] = first.body["number"].clone();
        }
        m
    };
    play(ctx, &at(20, "issue-closed")).await;
    assert_eq!(told(p, "note.closed"), [key(&impl_)]);
    (impl_, at)
}

/// The bridge clears the worker. Gives the event that says so.
async fn clear(p: &Player, seq: u64, worker: &Value) -> Message {
    let doc = format!("doc.bridge.seat.{}", key(worker));
    revise(p, "bridge.host-b", &doc, |d| d["cleared"] = json!(true)).await;
    let mut m = event("bridge/evt.bridge.seat.v1.examples/ok/cleared-pending", seq);
    m.body["seat"] = worker.clone();
    m.body["task"] = json!({"repo":worker["repo"],"issue":worker["issue"]});
    m
}

async fn capacity(p: &Player, n: u64) {
    revise(p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(n)
    })
    .await;
}

#[tokio::test]
async fn a_task_opened_again_gets_one_bind_with_again_and_the_next_number() {
    #[derive(PartialEq)]
    enum Clear {
        BeforeLabel,
        AfterLabel,
        CutNote,
        Paused,
    }
    use Clear::*;
    for order in [BeforeLabel, AfterLabel, CutNote, Paused] {
        let cleared_first = order == BeforeLabel;
        let (p, unit, ctx, labelled) = setup().await;
        let answering = p.answer_requests(&unit).await;
        let (impl_, at) = taken_back(&p, &ctx, &labelled).await;
        let binds = || all(&p, "req.bridge.bind");
        if cleared_first {
            let cleared = clear(&p, 21, &impl_).await;
            play(&ctx, &cleared).await;
        }
        play(&ctx, &at(22, "issue-opened")).await;
        assert_eq!(binds().len(), 1, "the issue has no new label yet");
        let again = at(23, "labelled");
        fold(&p, &again).await;
        play(&ctx, &again).await;
        if !cleared_first {
            assert!(wait(&p).contains("yet to clear"), "{}", wait(&p));
            // Room alone does not make the bridge take it.
            play(&ctx, &at(23, "labelled")).await;
            let rules = event("rules/evt.rules.changed.v1.examples/ok/set", 24);
            play(&ctx, &rules).await;
            assert_eq!(binds().len(), 1);
            let cleared = clear(&p, 25, &impl_).await;
            if order == Paused {
                capacity(&p, 0).await;
                play(&ctx, &cleared).await;
                let park = decisions(&p, "park").pop().unwrap();
                assert_eq!(park.body["trigger"], 25);
                assert_eq!(park.body["paused"], true);
                // Lose the ack. Only a new trigger may take the place.
                capacity(&p, 1).await;
                play(&ctx, &cleared).await;
                assert_eq!(binds().len(), 1);
                let resume = event("rules/evt.rules.changed.v1.examples/ok/set", 26);
                play(&ctx, &resume).await;
            } else {
                if order == CutNote {
                    // A published assignment still owes its note after a cut.
                    let mut interrupted = service();
                    interrupted.notes = Arc::new(CutDelivery);
                    let cut = interrupted.handle(&ctx, &cleared).await;
                    assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
                    assert_eq!(binds().len(), 2);
                    assert_eq!(all(&p, "note.assign").len(), 1);
                }
                play(&ctx, &cleared).await;
                play(&ctx, &cleared).await;
            }
        }
        play(&ctx, &again).await;
        assert_eq!(binds().len(), 2, "{cleared_first}");
        let bind = binds().pop().unwrap();
        assert_eq!(bind.body["worker"], impl_);
        assert_eq!(bind.body["again"], true);
        assert_eq!(bind.body["life"], 22);
        assert_eq!(bind.body["number"], 2);
        assert_eq!(all(&p, "note.assign").len(), 2, "{cleared_first}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_cleared_worker_is_not_bound_twice_when_reporting_a_refusal_is_cut() {
    for paused in [true, false] {
        for replay_first in [true, false] {
            refused_clear(paused, Retry::Room { replay_first }).await;
        }
    }
}

#[tokio::test]
async fn a_relabelled_replacement_consumes_the_cleared_delivery() {
    refused_clear(false, Retry::Relabel).await;
}

enum Retry {
    Room { replay_first: bool },
    Relabel,
}

async fn refused_clear(paused: bool, retry: Retry) {
    use crate::room::refused_offers;

    let (mut p, unit, ctx, labelled) = setup().await;
    let answering = p.answer_requests(&unit).await;
    let (worker, at) = taken_back(&p, &ctx, &labelled).await;
    play(&ctx, &at(22, "issue-opened")).await;
    let label = at(23, "labelled");
    let next = at(26, "labelled");
    drop(at);
    fold(&p, &label).await;
    let cleared = if paused {
        // The document is ahead of the cleared event when the label parks.
        let cleared = clear(&p, 25, &worker).await;
        capacity(&p, 0).await;
        play(&ctx, &label).await;
        assert_eq!(decisions(&p, "park").pop().unwrap().body["paused"], true);
        capacity(&p, 1).await;
        cleared
    } else {
        play(&ctx, &label).await;
        assert!(wait(&p).contains("yet to clear"));
        clear(&p, 25, &worker).await
    };
    assert!(answering.findings().is_empty());
    drop(answering);

    if matches!(retry, Retry::Relabel) {
        let request = unanswered_at(&p, &ctx, &cleared, 2).await;
        assert_eq!(request.body["number"], 2);
        fold(&p, &next).await;
        play(&ctx, &next).await;
        let doc = format!("doc.bridge.seat.{}", key(&worker));
        revise(&p, "bridge.host-b", &doc, |d| d["voided"] = json!([2])).await;
    }

    let refused = Reply::refused("tree in use");
    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", refused);
    let answering = p.answer_requests(&unit).await;
    let binds = || all(&p, "req.bridge.bind").len();
    p.hub.cut("evt.coordinator.decision", 0);
    let cut = service().handle(&ctx, &cleared).await;
    assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
    assert!(refused_offers(&p).is_empty());
    let Retry::Room { replay_first } = retry else {
        let numbers = || {
            all(&p, "req.bridge.bind")
                .into_iter()
                .map(|m| m.body["number"].as_u64().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(numbers(), [1, 2, 2, 3]);
        for event in [&cleared, &next, &cleared] {
            let outcome = service().handle(&ctx, event).await;
            assert_eq!(numbers(), [1, 2, 2, 3], "{outcome:?}");
            assert_eq!(outcome, Handled::Done);
            assert_eq!(refused_offers(&p), [26]);
        }
        assert!(answering.findings().is_empty());
        return;
    };
    assert_eq!(binds(), 2);
    if replay_first {
        for _ in 0..2 {
            play(&ctx, &cleared).await;
            assert_eq!(binds(), 2);
            assert_eq!(refused_offers(&p), [25]);
        }
    }

    // A rules revision makes the refused choice eligible again.
    capacity(&p, 2).await;
    let room = event("rules/evt.rules.changed.v1.examples/ok/set", 26);
    play(&ctx, &room).await;
    assert_eq!(binds(), 3);
    assert_eq!(refused_offers(&p), [25, 26]);
    // The row now remembers 26. The published decision still covers 25.
    play(&ctx, &cleared).await;
    play(&ctx, &room).await;
    assert_eq!(binds(), 3);
    assert_eq!(refused_offers(&p), [25, 26]);
    assert!(answering.findings().is_empty());
}

/// The document shows the worker cleared until the bridge has written the
/// bind. That does not make the bind void.
#[tokio::test]
async fn an_unanswered_bind_of_a_task_opened_again_is_asked_again() {
    let (p, unit, ctx, labelled) = setup().await;
    let answering = p.answer_requests(&unit).await;
    let (impl_, at) = taken_back(&p, &ctx, &labelled).await;
    clear(&p, 21, &impl_).await;
    play(&ctx, &at(22, "issue-opened")).await;
    let again = at(23, "labelled");
    fold(&p, &again).await;
    drop(answering);
    unanswered_at(&p, &ctx, &again, 2).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &again).await;
    let binds = all(&p, "req.bridge.bind");
    assert_eq!(binds.len(), 3);
    assert_eq!(binds[1].body, binds[2].body);
    assert_eq!(binds[2].body["again"], true);
    assert_eq!(binds[2].body["life"], 22);
    assert_eq!(binds[2].body["number"], 2);
    assert_eq!(all(&p, "note.assign").len(), 2);
    assert!(answering.findings().is_empty());
}

/// A coordinator that sent no `life` got the bind written and lost the reply.
/// The bridge refuses the retry, which has one, but the binding is in force.
#[tokio::test]
async fn a_binding_written_without_life_is_taken_up_and_told_of_the_end() {
    let (mut p, unit, ctx, labelled) = setup().await;
    let answering = p.answer_requests(&unit).await;
    let (impl_, at) = taken_back(&p, &ctx, &labelled).await;
    clear(&p, 21, &impl_).await;
    play(&ctx, &at(22, "issue-opened")).await;
    let again = at(23, "labelled");
    let closed = at(30, "issue-closed");
    drop(at);
    fold(&p, &again).await;
    drop(answering);
    let d = service();
    let (outcome, ()) = tokio::join!(d.handle(&ctx, &again), async {
        asked(&p, 2).await;
        let request = all(&p, "req.bridge.bind").pop().unwrap();
        p.clock.set(request.env.until.unwrap());
    });
    assert_eq!(outcome, Handled::Done);
    let mut written = all(&p, "req.bridge.bind").pop().unwrap().body;
    let fields = written.as_object_mut().unwrap();
    fields.remove("worker");
    fields.remove("life");
    let doc = format!("doc.bridge.seat.{}", key(&impl_));
    revise(&p, "bridge.host-b", &doc, |d| {
        d.as_object_mut().unwrap().remove("cleared");
        d["bindings"].as_array_mut().unwrap().push(written);
    })
    .await;
    let refused = Reply::refused("this step wrote binding 2");
    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", refused);
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &again).await;
    play(&ctx, &again).await;
    let binds = all(&p, "req.bridge.bind");
    assert_eq!(binds.len(), 3);
    assert_eq!(binds[2].body["life"], 22);
    assert_eq!(all(&p, "note.assign").len(), 2);
    play(&ctx, &closed).await;
    assert_eq!(told(&p, "note.closed"), [key(&impl_), key(&impl_)]);
    assert!(answering.findings().is_empty());
}

/// The next lifetime waits for the void, and no other event does (#4239).
#[tokio::test]
async fn an_issue_opened_again_waits_for_a_silent_bridge_in_the_list() {
    let (p, _, ctx, m) = setup_route(19, true, false).await;
    let request = unanswered(&p, &ctx, &m).await;
    let landed = landed(20, Some(12), Some(40));
    let opened = issue(30, "issue-opened");
    for (n, event) in [(2, &landed), (3, &opened)] {
        let d = service();
        let (outcome, ()) = tokio::join!(d.handle(&ctx, event), async {
            asked(&p, n).await;
            let fence = all(&p, "req.bridge.bind").pop().unwrap();
            assert_eq!(fence.body["void"], true);
            p.clock.set(fence.env.until.unwrap());
        });
        assert_eq!(outcome, Handled::Done);
        assert!(ended(&ctx).await);
    }
    assert_eq!(open_binds(&ctx).await.0, hgl_ai_kit::Level::Warn);

    seat(&p, request.body["worker"].clone(), |d| {
        d["bindings"] = json!([]);
        d["voided"] = json!([request.body["number"]]);
    })
    .await;
    p.clock.advance(chrono::Duration::seconds(300));
    let due = binds_due(&p, &ctx, 1).await.pop().unwrap();
    play(&ctx, &due).await;
    assert!(!ended(&ctx).await);
    assert_eq!(open_binds(&ctx).await.0, hgl_ai_kit::Level::Ok);
}

/// Nothing else starts the task here, since N is 0.
#[tokio::test]
async fn an_operators_step_binds_the_cleared_worker_of_a_task_opened_again() {
    use crate::step::{assign, refusal, request, set_aside, take};
    let (p, unit, ctx, labelled) = setup().await;
    let answering = p.answer_requests(&unit).await;
    let (impl_, at) = taken_back(&p, &ctx, &labelled).await;
    capacity(&p, 0).await;
    play(&ctx, &at(22, "issue-opened")).await;
    let again = at(23, "labelled");
    fold(&p, &again).await;
    play(&ctx, &again).await;
    let number = labelled.body["number"].as_u64().unwrap();
    let why = refusal(take(&ctx, &request("ov-1", number, assign())).await);
    assert!(why.contains("yet to clear"), "{why}");
    assert_eq!(all(&p, "req.bridge.bind").len(), 1);

    clear(&p, 24, &impl_).await;
    set_aside(take(&ctx, &request("ov-2", number, assign())).await);
    let binds = all(&p, "req.bridge.bind");
    assert_eq!(binds.len(), 2);
    assert_eq!(binds[1].body["worker"], impl_);
    assert_eq!(binds[1].body["again"], true);
    assert_eq!(binds[1].body["life"], 22);
    assert_eq!(binds[1].body["number"], 2);
    assert_eq!(all(&p, "note.assign").len(), 2);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_pin_is_told_and_so_is_the_implementor_bound_late_to_take_it_over() {
    let (p, _, ctx, m) = super::sendbacks::pin_update(1).await;
    let request = unanswered(&p, &ctx, &m).await;
    let impl_ = request.body["worker"].clone();
    assert_eq!(impl_["role"], "impl");
    let end = landed(20, Some(12), Some(40));
    let d = service();
    let (outcome, ()) = tokio::join!(d.handle(&ctx, &end), async {
        asked(&p, 2).await;
        let fence = all(&p, "req.bridge.bind").pop().unwrap();
        assert_eq!(fence.body["void"], true);
        assert_eq!(fence.body["step"], request.body["step"]);
        p.clock.set(fence.env.until.unwrap());
    });
    assert_eq!(outcome, Handled::Done);
    let pin = worker("pin", "demo", 12);
    assert_eq!(told(&p, "note.landed"), [key(&pin)]);
    assert!(decisions(&p, "sendback").is_empty());
    bridge_wrote(&p, &request).await;
    let mut wrote = event("bridge/evt.bridge.seat.v1.examples/ok/bound", 30);
    wrote.body["seat"] = impl_.clone();
    play(&ctx, &wrote).await;
    play(&ctx, &wrote).await;
    // The takeover did start, so it is on record, though nobody gets its work.
    let said = decisions(&p, "sendback");
    assert_eq!(said.len(), 1);
    assert_eq!(said[0].env.id, request.body["step"]);
    assert_eq!(said[0].body["binding"]["worker"], impl_);
    assert_eq!(told(&p, "note.landed"), sorted(&[pin, impl_]));
    assert!(all(&p, "note.sendback").is_empty());
}

#[path = "closing_order.rs"]
mod order;

#[path = "closing_replay.rs"]
mod replay;

/// Its last number is not known, so the next lifetime waits (#4394).
#[tokio::test]
async fn a_reopening_waits_until_the_seat_document_can_be_read() {
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    play(&ctx, &landed(20, Some(12), Some(40))).await;
    let key = "doc.bridge.seat.worker.impl.demo.12";
    revise(&p, "bridge.host-a", key, |d| d["voided"] = json!("none")).await;
    let opened = issue(30, "issue-opened");
    for _ in 0..2 {
        play(&ctx, &opened).await;
        assert!(ended(&ctx).await);
    }
    assert_eq!(open_binds(&ctx).await.0, hgl_ai_kit::Level::Warn);

    revise(&p, "bridge.host-a", key, |d| d["voided"] = json!([])).await;
    p.clock.advance(chrono::Duration::seconds(300));
    let due = binds_due(&p, &ctx, 1).await.pop().unwrap();
    play(&ctx, &due).await;
    assert!(!ended(&ctx).await);
    assert_eq!(open_binds(&ctx).await.0, hgl_ai_kit::Level::Ok);
}

/// The end is done. What came of the open bind is read once that can be.
#[tokio::test]
async fn an_ended_task_settles_its_open_bind_once_the_document_can_be_read() {
    let (p, _, ctx, m) = setup_route(19, true, false).await;
    let request = unanswered(&p, &ctx, &m).await;
    let bound = request.body["worker"].clone();
    let doc = format!("doc.bridge.seat.{}", key(&bound));
    seat(&p, bound, |d| {
        d["bindings"] = json!([]);
        d["voided"] = json!("none");
    })
    .await;
    play(&ctx, &landed(20, Some(12), Some(40))).await;
    assert!(ended(&ctx).await);
    let (level, detail) = open_binds(&ctx).await;
    assert_eq!(level, hgl_ai_kit::Level::Warn);
    assert!(detail.contains(&doc), "{detail}");

    let number = &request.body["number"];
    revise(&p, "bridge.host-b", &doc, |d| d["voided"] = json!([number])).await;
    p.clock.advance(chrono::Duration::seconds(300));
    let due = binds_due(&p, &ctx, 1).await.pop().unwrap();
    play(&ctx, &due).await;
    assert_eq!(all(&p, "req.bridge.bind").len(), 1);
    let pool = ctx.hub.doc_get("doc.coordinator.pool").await.unwrap();
    let end = &pool.unwrap().value["row"]["closing"]["end"];
    assert!(end["binds"].as_array().is_none_or(Vec::is_empty), "{end}");
    assert_eq!(open_binds(&ctx).await.0, hgl_ai_kit::Level::Ok);
}

#[tokio::test]
async fn interrupted_reopen_does_not_repeat_completed_unrelated_ranges() {
    use super::altered::{Altered, counted};
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    play(&ctx, &pull(20, 40, "pull-request-closed")).await;
    play(&ctx, &issue(21, "issue-closed")).await;
    assert!(ended(&ctx).await);
    let opened = issue(30, "issue-opened");
    let range = hgl_ai_coordinator::Tuning::default().history_reads as u64;
    let mut other = issue(0, "issue-opened");
    other.body["number"] = json!(99);
    other.env.about.as_mut().unwrap().issue = Some(99);
    for n in 0..(30 + 3 * range) {
        other.env.id = format!("other-{n}");
        if n % 2 == 0 {
            let mut skipped = event("rules/evt.rules.changed.v1.examples/ok/set", 0);
            skipped.env.id = other.env.id.clone();
            inject(&p, &mut skipped);
        } else {
            inject(&p, &mut other);
        }
    }
    let mut cut = ctx.clone();
    cut.hub = Arc::new(Altered {
        interrupt_after: Some(other.place.seq - 1),
        ..Altered::new(&ctx)
    });
    let result = service().handle(&cut, &opened).await;
    assert!(matches!(result, Handled::Stuck(_)), "{result:?}");
    let (restart, calls) = counted(&ctx);
    play(&restart, &opened).await;
    assert!(!ended(&ctx).await);
    let calls = calls.lock().unwrap();
    let reads = calls
        .iter()
        .filter(|c| c.starts_with("event_next evt.forge.issue,"))
        .count();
    assert!(reads <= range as usize + 1, "{reads} reads after restart");
}
