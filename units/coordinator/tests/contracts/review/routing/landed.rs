//! `req.coordinator.review`: the release unit asks for the review of a head
//! that landed without one, for the issue U that it filed (#4638).
use super::*;
use crate::{
    question::{answer, ask},
    room::assigned,
    step::{assign, over, refusal, request, set_aside, take},
};
use hgl_ai_kit::{State, hub::memory::Stored};

const U: u64 = 73;
const CLOSED_AT: &str = "2026-12-20T09:00:00Z";

/// demo#40 of the task demo#12 has landed at HEAD, and U is open. A family of
/// gpt wrote the change.
async fn setup_landed() -> (Player, UnitToml, Ctx) {
    let (p, unit, ctx, _) = setup_route(14, true, false).await;
    upgrade(&p, 20);
    let wrote = wrote(&p);
    let landing = landing(&p);
    play(&ctx, &landing).await;
    timeline(&p, &[&wrote, &landing]).await;
    play(&ctx, &issue(&p, "issue-opened")).await;
    (p, unit, ctx)
}

/// The turn that wrote the change, as EVT holds it.
fn wrote(p: &Player) -> Message {
    let mut m = writer(0);
    m.env.id = "wrote-40".into();
    m.body["family"] = json!("gpt");
    inject(p, &mut m);
    m
}

fn landing(p: &Player) -> Message {
    let mut m = event("lander/evt.lander.landed.v1.examples/ok/by-rules", 0);
    m.env.id = "landed-40".into();
    let a = m.env.about.as_mut().unwrap();
    a.repo = Some("demo".into());
    (a.issue, a.pr) = (Some(12), Some(40));
    a.head = Some(HEAD.into());
    inject(p, &mut m);
    m
}

fn rows(events: &[&Message]) -> Value {
    let row = |m: &&Message| {
        json!({"place":m.place.seq,"id":m.env.id,"kind":m.env.kind,"sender":m.env.sender,
            "at":"20261219T090000Z","state":"LANDED"})
    };
    events.iter().map(row).collect()
}

/// State's timeline of the task that the change was of.
async fn timeline(p: &Player, events: &[&Message]) {
    let last = events.last().unwrap();
    let doc = json!({"repo":"demo","issue":12,"rows":rows(events),
        "folded":{"place":last.place.seq,"id":last.env.id}});
    let state = p.connect("state");
    let key = "doc.state.timeline.demo.12";
    state.doc_create(key, doc).await.unwrap();
}

/// The forge's word on U.
fn issue(p: &Player, kind: &str) -> Message {
    let mut m = event("forge/evt.forge.issue.v1.examples/ok/labelled", 0);
    m.env.id = format!("{kind}-{}", p.hub.stored().len());
    m.env.about.as_mut().unwrap().repo = Some("demo".into());
    m.body = json!({"kind":kind,"number":U});
    if kind == "issue-closed" {
        m.body["closed_at"] = json!(CLOSED_AT);
    }
    inject(p, &mut m);
    m
}

fn wanted(id: &str, edit: impl FnOnce(&mut Value)) -> Message {
    let mut e = json!({
        "env":{"id":id,"kind":"req.coordinator.review","v":1,"time":"20261224T130000Z",
            "sender":"release","until":"20261224T130100Z",
            "about":{"repo":"demo","issue":U,"pr":40,"head":HEAD}},
        "body":{"base":MAIN}
    });
    edit(&mut e);
    Message::decode(&serde_json::to_vec(&e).unwrap(), Place::new("REQ", 1)).unwrap()
}

async fn reply(ctx: &Ctx, m: &Message) -> Reply {
    service().request(ctx, m).await
}

/// The decision that asks for the review.
async fn accepted(ctx: &Ctx, id: &str) -> String {
    of_accepted(&reply(ctx, &wanted(id, |_| ())).await)
}

fn of_accepted(reply: &Reply) -> String {
    assert_eq!(reply.state, State::Accepted, "{reply:?}");
    let value = reply.value.as_ref().unwrap();
    assert_eq!(value.as_object().unwrap().len(), 1);
    value["id"].as_str().unwrap().to_owned()
}

/// Why it was refused, by the coordinator's own word.
fn of_refused(reply: Reply, again: bool) -> String {
    assert_eq!(reply.state, State::Refused, "{reply:?}");
    assert_eq!(reply.value, Some(json!({"again":again})), "{reply:?}");
    reply.reason.unwrap()
}

async fn not_yet(ctx: &Ctx, id: &str) -> String {
    of_refused(reply(ctx, &wanted(id, |_| ())).await, true)
}

fn binds(p: &Player) -> Vec<Message> {
    all(p, "req.bridge.bind")
}

/// The reviewer's receipt for this note.
fn answers(p: &Player, note: &Message, verdict: &str) -> Message {
    let mut m = receipt(note, 0, NEON, verdict);
    m.env.id = format!("receipt-{}", note.place.seq);
    inject(p, &mut m);
    m
}

/// A turn of U's reviewer on this note.
fn turn_of(p: &Player, example: &str, id: &str, note: &Message) -> Message {
    reviewer_turn(p, example, id, note, |m| {
        m.env.about.as_mut().unwrap().issue = Some(U);
        m.body["task"]["issue"] = json!(U);
    })
}

/// The ends of U on record.
fn ends(p: &Player) -> Vec<Message> {
    let mut found = decisions(p, "closed");
    found.retain(|m| m.env.about.as_ref().unwrap().issue == Some(U));
    found
}

fn text(m: &Message) -> &str {
    m.body["text"].as_str().unwrap()
}

/// The bridge clears the reviewer that U had.
async fn cleared(p: &Player) {
    let key = format!("doc.bridge.seat.worker.review.demo.{U}");
    revise(p, "bridge.host-b", &key, |d| d["cleared"] = json!(true)).await;
}

#[tokio::test]
async fn a_landed_head_gets_one_review_by_a_reviewer_that_did_not_write_it() {
    let (mut p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    let mut found = event("roles/evt.roles.receipt.v2.examples/ok/findings", 0);
    found.env.id = "earlier-findings".into();
    found.body["evidence"] = json!("The lock is never released.");
    inject(&p, &mut found);
    let places = json!([found.place.seq, 999_999]);
    let ask = wanted("rel-1", |e| e["body"]["findings"] = places);
    let first = reply(&ctx, &ask).await;
    let id = of_accepted(&first);
    assert!(!first.repeated);

    // The same request again, and another one while the review is out.
    let again = reply(&ctx, &ask).await;
    assert_eq!((of_accepted(&again), again.repeated), (id.clone(), true));
    assert_eq!(accepted(&ctx, "rel-2").await, id);
    let (notes, steps) = (asks(&p), decisions(&p, "review"));
    assert_eq!((notes.len(), steps.len(), binds(&p).len()), (1, 1, 1));

    let step = &steps[0];
    assert_eq!(
        (&step.env.id, &step.body["state"]),
        (&id, &json!("applied"))
    );
    assert_eq!(step.body["binding"]["worker"]["issue"], U);
    // The mix names a model of the writer's family first.
    assert_eq!(step.body["binding"]["model"], NEON);
    let note = &notes[0];
    for m in [step, note] {
        let about = m.env.about.as_ref().unwrap();
        assert_eq!((about.issue, about.pr), (Some(U), Some(40)));
        assert_eq!(about.head.as_deref(), Some(HEAD));
    }
    assert_eq!(note.body["base"], MAIN);
    assert_eq!(note.body["review"], json!({"round":1}));
    let said = text(note);
    assert!(said.contains("> The lock is never released."), "{said}");
    assert!(said.contains(&format!("EVT {}", found.place.seq)), "{said}");
    assert!(said.contains("EVT 999999: they cannot be read"), "{said}");
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_new_request_after_a_receipt_is_a_new_review() {
    let (p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    let first = accepted(&ctx, "rel-1").await;
    bridge_wrote(&p, &binds(&p)[0]).await;
    let clean = answers(&p, &asks(&p)[0], "clean");
    for _ in 0..2 {
        play(&ctx, &clean).await;
    }
    assert_eq!(asks(&p).len(), 1);
    // The first answer stands, however late.
    assert_eq!(accepted(&ctx, "rel-1").await, first);
    assert_eq!(asks(&p).len(), 1);
    assert_ne!(accepted(&ctx, "rel-2").await, first);
    assert_eq!(asks(&p).len(), 2);
    // Its reviewer is bound already.
    assert_eq!(binds(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_review_waits_for_a_reviewer_that_is_free() {
    let (p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    let mut offers = Value::Null;
    revise(&p, "rules", "doc.rules.rules", |r| {
        let models = &mut r["mix"][0]["models"];
        offers = models.clone();
        models.as_array_mut().unwrap().truncate(1);
    })
    .await;
    let why = not_yet(&ctx, "rel-1").await;
    assert!(why.contains("no reviewer is free"), "{why}");
    assert!(asks(&p).is_empty() && binds(&p).is_empty());
    assert!(decisions(&p, "review").is_empty());

    revise(&p, "rules", "doc.rules.rules", |r| {
        r["mix"][0]["models"] = offers;
    })
    .await;
    // That ID has its answer. A new one asks anew.
    assert_eq!(not_yet(&ctx, "rel-1").await, why);
    assert!(asks(&p).is_empty());
    accepted(&ctx, "rel-2").await;
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn only_what_waiting_does_not_mend_is_refused_for_good() {
    let (p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    // Nothing proves whose pull request 41 is.
    let other = wanted("rel-1", |e| e["env"]["about"]["pr"] = json!(41));
    for repeated in [false, true] {
        let reply = reply(&ctx, &other).await;
        assert_eq!(reply.repeated, repeated);
        let why = of_refused(reply, false);
        assert!(why.contains("writers of demo#41 are not known"), "{why}");
    }
    let key = "doc.state.timeline.demo.12";
    let mut kept = Value::Null;
    revise(&p, "state", key, |d| {
        kept = d["rows"].clone();
        d["rows"] = json!([kept[1]]);
    })
    .await;
    // State has read the landing, and no turn that wrote the head.
    let why = of_refused(reply(&ctx, &wanted("rel-2", |_| ())).await, false);
    assert!(why.contains("writers of demo#40 are not known"), "{why}");
    // Before it has the landing, the turn can still come.
    revise(&p, "state", key, |d| d["rows"] = json!([])).await;
    let why = not_yet(&ctx, "rel-3").await;
    assert!(why.contains("yet to read its landing"), "{why}");
    assert!(asks(&p).is_empty());
    revise(&p, "state", key, |d| d["rows"] = kept).await;
    accepted(&ctx, "rel-4").await;
    assert!(answering.findings().is_empty());
}

/// Such a refusal has no value, so the sender keeps the ID.
#[tokio::test]
async fn a_request_that_cannot_be_read_spends_no_id() {
    let (p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    let bad: [fn(&mut Value); 5] = [
        |e| e["env"]["sender"] = json!("operator"),
        |e| e["env"]["about"]["pr"] = json!(U),
        |e| {
            e["env"]["about"].as_object_mut().unwrap().remove("head");
        },
        |e| e["body"]["base"] = json!("main"),
        |e| {
            e["body"]["findings"] = json!([]);
            e["body"]["closing"] = json!({"closed_at":CLOSED_AT});
        },
    ];
    for edit in bad {
        let reply = reply(&ctx, &wanted("rel-1", edit)).await;
        assert_eq!((reply.state, reply.value), (State::Refused, None));
    }
    accepted(&ctx, "rel-1").await;
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

/// The task ends by its closing alone: the landed pull request is none of its
/// own, and nobody has to be told.
#[tokio::test]
async fn a_closed_issue_is_not_reviewed_until_it_is_opened_again() {
    let (mut p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &issue(&p, "issue-closed")).await;
    let end = ends(&p);
    assert_eq!(end.len(), 1);
    assert_eq!(end[0].body["rule"], "task-end");
    assert_eq!(end[0].env.about.as_ref().unwrap().pr, None);
    let closed = "demo#73 is closed: open it again, and the review is asked for";
    assert_eq!(not_yet(&ctx, "rel-1").await, closed);

    let opened = issue(&p, "issue-opened");
    play(&ctx, &opened).await;
    assert_eq!(not_yet(&ctx, "rel-1").await, closed);
    assert!(asks(&p).is_empty());
    accepted(&ctx, "rel-2").await;
    assert_eq!((asks(&p).len(), binds(&p).len()), (1, 1));
    let bind = binds(&p).remove(0);
    assert_eq!(bind.body["again"], true);
    assert_eq!(bind.body["life"], opened.place.seq);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_closing_by_hand_after_findings_gets_one_more_review_once_all_is_cleared() {
    let (mut p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    let first = accepted(&ctx, "rel-1").await;
    bridge_wrote(&p, &binds(&p)[0]).await;
    let finding = answers(&p, &asks(&p)[0], "findings");
    play(&ctx, &finding).await;
    // The answer names an applied decision about U that came before its end.
    play(&ctx, &issue(&p, "issue-closed")).await;
    let step = decisions(&p, "review").remove(0);
    let end = ends(&p).remove(0);
    assert_eq!(
        (&step.env.id, &step.body["state"]),
        (&first, &json!("applied"))
    );
    assert_eq!(step.env.about.as_ref().unwrap().issue, Some(U));
    assert!(step.place.seq < end.place.seq);
    assert_eq!(all(&p, "note.closed").len(), 1);

    let opened = issue(&p, "issue-opened");
    play(&ctx, &opened).await;
    let after = |id: &str| {
        wanted(id, |e| {
            e["body"]["findings"] = json!([finding.place.seq]);
            e["body"]["closing"] = json!({"closed_at":CLOSED_AT});
        })
    };
    let why = of_refused(reply(&ctx, &after("rel-2")).await, true);
    assert!(why.contains("yet to clear its earlier worker"), "{why}");
    assert_eq!(asks(&p).len(), 1);

    cleared(&p).await;
    let next = of_accepted(&reply(&ctx, &after("rel-3")).await);
    assert_ne!(next, first);
    let (notes, binds) = (asks(&p), binds(&p));
    assert_eq!((notes.len(), binds.len()), (2, 2));
    assert_eq!(binds[1].body["number"], 2);
    assert_eq!(binds[1].body["again"], true);
    assert_eq!(binds[1].body["life"], opened.place.seq);
    let said = text(&notes[1]);
    assert!(
        said.contains(CLOSED_AT) && said.contains("> Check this"),
        "{said}"
    );
    // The answers of the life before stand.
    assert_eq!(accepted(&ctx, "rel-1").await, first);
    assert_eq!(asks(&p).len(), 2);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn the_issue_gets_no_author_while_the_review_is_out() {
    let (p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    counts(&p, 1).await;
    accepted(&ctx, "rel-1").await;
    bridge_wrote(&p, &binds(&p)[0]).await;
    play(&ctx, &queued(&p, 500, U).await).await;
    play(&ctx, &changed(501)).await;
    assert!(assigned(&p).is_empty());
    let mut step = request("ov-1", U, assign());
    step.body["item"]["repo"] = json!("demo");
    let why = refusal(take(&ctx, &step).await);
    assert!(why.contains("a review of #40"), "{why}");
    assert!(assigned(&p).is_empty());

    play(&ctx, &answers(&p, &asks(&p)[0], "findings")).await;
    assert_eq!(assigned(&p), [U]);
    // Its author is at work, so no review of the landed head starts.
    let why = not_yet(&ctx, "rel-2").await;
    assert!(why.contains("author"), "{why}");
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_reviewer_that_fails_or_stops_is_asked_again_as_in_any_task() {
    let (mut p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    let first = accepted(&ctx, "rel-1").await;
    bridge_wrote(&p, &binds(&p)[0]).await;
    let ask = asks(&p).remove(0);
    let crash = turn_of(&p, "failed", "crash-1", &ask);
    for _ in 0..2 {
        play(&ctx, &crash).await;
        assert_eq!((asks(&p).len(), told(&p).len()), (2, 0));
    }
    let next = asks(&p).remove(1);
    assert_eq!(next.env.recipient(), ask.env.recipient());
    assert_eq!(next.body, ask.body);
    // The request in force is the one that is named.
    let second = accepted(&ctx, "rel-2").await;
    assert_ne!(second, first);
    assert_eq!(second, decisions(&p, "review")[1].env.id);

    // One that ends with no receipt is told, and the operator's step works.
    let idle = turn_of(&p, "ended-idle-nothing-refused", "idle-1", &next);
    play(&ctx, &idle).await;
    let said = told(&p);
    assert_eq!(said.len(), 1);
    assert!(reason(&said[0]).contains(&format!("the review of {HEAD}")));
    over(&p, &next).await;
    queued(&p, 500, U).await;
    let mut step = request("ov-1", U, json!({"step":"review"}));
    step.body["item"] = json!({"repo":"demo","issue":U,"pr":40,"head":HEAD});
    set_aside(take(&ctx, &step).await);
    assert_eq!(asks(&p).len(), 3);
    let third = accepted(&ctx, "rel-3").await;
    assert_eq!(third, decisions(&p, "review")[2].env.id);

    // A receipt for an earlier note of it answers it too.
    play(&ctx, &answers(&p, &next, "clean")).await;
    assert_ne!(accepted(&ctx, "rel-4").await, third);
    assert_eq!((asks(&p).len(), binds(&p).len()), (4, 1));
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_failed_review_waits_until_a_reviewer_can_be_picked_again() {
    let (p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    let first = accepted(&ctx, "rel-1").await;
    bridge_wrote(&p, &binds(&p)[0]).await;
    let mut offers = Value::Null;
    revise(&p, "rules", "doc.rules.rules", |r| {
        let models = &mut r["mix"][0]["models"];
        offers = models.clone();
        models.as_array_mut().unwrap().truncate(1);
    })
    .await;
    play(&ctx, &turn_of(&p, "failed", "crash-1", &asks(&p)[0])).await;
    assert_eq!(asks(&p).len(), 1);
    // It is still out, for whoever asks.
    assert_eq!(accepted(&ctx, "rel-2").await, first);
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["mix"][0]["models"] = offers;
    })
    .await;
    let mut rules = changed(0);
    rules.env.id = "rules-back".into();
    inject(&p, &mut rules);
    play(&ctx, &rules).await;
    assert_eq!(asks(&p).len(), 2);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_open_question_to_the_owner_holds_the_review() {
    const Q: &str = "q-0123abcd";
    let (p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    ask(&p, Q, Some("demo#73")).await;
    let why = not_yet(&ctx, "rel-1").await;
    assert!(why.contains(Q), "{why}");
    assert!(asks(&p).is_empty());
    answer(&p, Q, "answered").await;
    accepted(&ctx, "rel-2").await;
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_cut_at_any_write_gives_one_review() {
    for (point, after) in [
        ("doc.coordinator.pool", 0),
        ("doc.coordinator.pool", 1),
        ("doc.coordinator.pool", 2),
        ("evt.coordinator.decision", 0),
    ] {
        let (p, unit, ctx) = setup_landed().await;
        let answering = p.answer_requests(&unit).await;
        p.hub.cut(point, after);
        let id = accepted(&ctx, "rel-1").await;
        assert_eq!(accepted(&ctx, "rel-1").await, id);
        let steps = decisions(&p, "review");
        assert_eq!((asks(&p).len(), steps.len()), (1, 1), "{point} {after}");
        assert_eq!(steps[0].env.id, id);
        let asked = binds(&p);
        let same = |m: &Message| m.body["step"] == *id;
        assert!(asked.iter().all(same), "{point} {after}");
        assert!(answering.findings().is_empty());
    }
}

/// The bind can still win, so the task keeps the reviewer that it asked for.
#[tokio::test]
async fn a_bind_with_no_answer_is_not_yet_and_is_finished_later() {
    let (p, _, ctx) = setup_landed().await;
    let (d, m) = (service(), wanted("rel-1", |_| ()));
    let (first, request) = tokio::join!(d.request(&ctx, &m), async {
        let is_bind = |m: Message| m.env.kind == "req.bridge.bind";
        let asked = |s: &Stored| is_bind(s.decode().unwrap());
        p.hub.until(|h| h.stored().iter().any(asked)).await;
        let request = binds(&p).pop().unwrap();
        p.clock.set(request.env.until.unwrap());
        request
    });
    let why = of_refused(first, true);
    assert!(why.contains("did not answer the bind"), "{why}");
    assert!(asks(&p).is_empty());
    bridge_wrote(&p, &request).await;
    let id = accepted(&ctx, "rel-2").await;
    assert_eq!(request.body["step"], *id);
    assert_eq!((asks(&p).len(), binds(&p).len()), (1, 1));
    assert_eq!(not_yet(&ctx, "rel-1").await, why);
}
