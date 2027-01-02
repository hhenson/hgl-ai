//! `req.coordinator.review`: the release unit asks for the review of a head
//! that landed without one, for the issue U that it filed (#4638).
use super::*;
use crate::{
    question::{answer, ask},
    room::assigned,
    step::{assign, over, refusal, request, set_aside, take},
};
use hgl_ai_kit::{Level, State, hub::memory::Stored};
use sha2::{Digest, Sha256};

pub(in crate::review::routing) const U: u64 = 73;
const CLOSED_AT: &str = "2026-12-20T09:00:00Z";

/// demo#40 of the task demo#12 has landed at HEAD, and U is open. A family of
/// gpt wrote the change.
pub(in crate::review::routing) async fn setup_landed() -> (Player, UnitToml, Ctx) {
    setup_with(14, Vec::new()).await
}

/// The same, with events of demo#12 from before the turn that wrote the head.
async fn setup_with(day: u8, mut before: Vec<Message>) -> (Player, UnitToml, Ctx) {
    let (p, unit, ctx, _) = setup_route(day, true, false).await;
    upgrade(&p, 20);
    for m in &mut before {
        inject(&p, m);
    }
    let wrote = wrote(&p);
    let landing = landing(&p);
    play(&ctx, &landing).await;
    let events: Vec<_> = before.iter().chain([&wrote, &landing]).collect();
    timeline(&p, &events).await;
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
    let (pr, merge) = (40, m.body["merge"]["merge_commit"].as_str().unwrap());
    let digest = format!("{:x}", Sha256::digest(format!("demo\0{pr}\0{merge}")));
    m.env.id = format!("merged-{}", &digest[..24]);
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

/// Another turn of the implementor of demo#12, with these heads.
fn turn_between(id: &str, start: &str, end: &str) -> Message {
    let mut m = writer(0);
    m.env.id = id.into();
    m.body["id"] = json!(format!("20261219T080000Z-{id}"));
    m.body["family"] = json!("gpt");
    m.body["start_head"] = json!(start);
    m.body["end_head"] = json!(end);
    m
}

/// Take a model from those that the rules offer for a review.
pub(super) async fn withdraw(p: &Player, model: &str) {
    revise(p, "rules", "doc.rules.rules", |r| {
        let models = r["mix"][0]["models"].as_array_mut().unwrap();
        models.retain(|m| m["model"] != model);
    })
    .await;
}

/// Do this, and let the time of the bind that it asks for run out.
async fn unanswered<T>(p: &Player, work: impl Future<Output = T>) -> (T, Message) {
    let old = binds(p).len();
    tokio::join!(work, async {
        let is_bind = |s: &&Stored| s.decode().unwrap().env.kind == "req.bridge.bind";
        let asked = |s: &[Stored]| s.iter().filter(is_bind).count() > old;
        p.hub.until(|h| asked(&h.stored())).await;
        let request = binds(p).pop().unwrap();
        p.clock.set(request.env.until.unwrap());
        request
    })
}

/// The forge's word on U.
pub(super) fn issue(p: &Player, kind: &str) -> Message {
    issue_of(p, U, kind)
}

fn issue_of(p: &Player, number: u64, kind: &str) -> Message {
    let mut m = event("forge/evt.forge.issue.v1.examples/ok/labelled", 0);
    m.env.id = format!("{kind}-{}", p.hub.stored().len());
    m.env.about.as_mut().unwrap().repo = Some("demo".into());
    m.body = json!({"kind":kind,"number":number});
    if kind == "issue-closed" {
        m.body["closed_at"] = json!(CLOSED_AT);
    }
    inject(p, &mut m);
    m
}

pub(in crate::review::routing) fn wanted(id: &str, edit: impl FnOnce(&mut Value)) -> Message {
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
pub(super) async fn accepted(ctx: &Ctx, id: &str) -> String {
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

/// The same reviewer's receipt for this note, but for another head.
fn answers_other(p: &Player, note: &Message) -> Message {
    let mut m = receipt(note, 0, NEON, "clean");
    m.env.id = "receipt-wrong".into();
    m.env.about.as_mut().unwrap().head = Some(MAIN.into());
    m.body["head"] = json!(MAIN);
    inject(p, &mut m);
    m
}

/// A turn of U's reviewer on this note.
pub(super) fn turn_of(p: &Player, example: &str, id: &str, note: &Message) -> Message {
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

/// One long finding is cut at its own bound, so the later ones stay in the note.
#[tokio::test]
async fn a_long_finding_leaves_room_for_the_later_ones() {
    let file = HostFile::new("landed-findings");
    file.set("sendback_evidence_bytes = 64\nsendback_note_bytes = 4096");
    let (p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    let mut places = Vec::new();
    for (id, evidence) in [
        ("long", "x".repeat(9000)),
        ("short", "The lock is never released.".into()),
    ] {
        let mut found = event("roles/evt.roles.receipt.v2.examples/ok/findings", 0);
        found.env.id = format!("findings-{id}");
        found.body["evidence"] = json!(evidence);
        inject(&p, &mut found);
        places.push(found.place.seq);
    }
    let ask = wanted("rel-1", |e| e["body"]["findings"] = json!(places));
    of_accepted(&file.start(service()).request(&ctx, &ask).await);
    let note = asks(&p).remove(0);
    let cut = format!("\n> {}\n> …", "x".repeat(64));
    assert!(text(&note).contains(&cut), "{}", text(&note));
    assert!(text(&note).contains("> The lock is never released."));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn the_landed_history_is_read_with_the_number_of_places_in_force() {
    let start = writer(0).body["start_head"].as_str().unwrap().to_owned();
    let mut heads = vec![MAIN.to_owned()];
    heads.extend((1..7).map(|n| format!("{n:040x}")));
    heads.push(start);
    for most in [3, 5] {
        let file = HostFile::new(&format!("landed-reads-{most}"));
        file.set(&format!("history_reads = {most}"));
        let turns = heads.windows(2).enumerate();
        let turns = turns.map(|(n, h)| turn_between(&format!("turn-{n}"), &h[0], &h[1]));
        let (p, unit, ctx) = setup_with(14, turns.collect()).await;
        let answering = p.answer_requests(&unit).await;
        let hub = Altered::new(&ctx);
        let reads = hub.reads.clone();
        let mut ctx = ctx.clone();
        ctx.hub = Arc::new(hub);
        let d = file.start(service());
        of_accepted(&d.request(&ctx, &wanted("rel-1", |_| ())).await);
        assert_eq!(*reads.lock().unwrap(), (0, most));
        assert!(answering.findings().is_empty());
    }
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
    // Nothing proves yet whose pull request 41 is.
    let other = |id: &str| wanted(id, |e| e["env"]["about"]["pr"] = json!(41));
    let why = of_refused(reply(&ctx, &other("rel-0")).await, true);
    assert!(why.contains("proved to be of no task yet"), "{why}");
    // It has merged, so nothing proves it any more.
    let mut merged = pr(0, "merged", HEAD, None);
    merged.env.id = "merged-41".into();
    merged.env.about.as_mut().unwrap().pr = Some(41);
    inject(&p, &mut merged);
    play(&ctx, &merged).await;
    let other = other("rel-1");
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

/// The one place that a reviewer could have goes to another task after the seats
/// were read, or the owner is asked after the questions were.
#[tokio::test]
async fn a_landed_change_is_picked_for_by_a_new_reading() {
    let mut bind = Value::Null;
    for since in ["nothing", "a place", "a question"] {
        let (p, unit, mut ctx) = setup_landed().await;
        let answering = p.answer_requests(&unit).await;
        accepted(&ctx, "rel-1").await;
        bridge_wrote(&p, &binds(&p)[0]).await;
        let ran_out = reviewer_turn(&p, "failed", "quota-1", &asks(&p)[0], |m| {
            m.env.about.as_mut().unwrap().issue = Some(U);
            m.body["task"]["issue"] = json!(U);
            quota::on_quota(m, "codex-b");
        });
        play(&ctx, &ran_out).await;
        assert_eq!(asks(&p).len(), 1);
        quota::another_reviewer(&p, &ctx).await;
        let known = binds(&p).len();
        let end = quota::end_of_another(&p);
        if since == "a place" {
            ctx = quota::taken_at(&p, &ctx, &bind).await;
        } else if since == "a question" {
            ctx = quota::asked_at_pick(&p, &ctx, U);
        }
        play(&ctx, &end).await;
        assert_eq!(binds(&p).len(), known + usize::from(since == "nothing"));
        assert_eq!(asks(&p).len(), 1 + usize::from(since == "nothing"));
        bind = binds(&p).pop().unwrap().body;
        let waits = quota::held(&ctx).await;
        assert_eq!(!waits.is_empty(), since == "a question");
        assert!(answering.findings().is_empty());
    }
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
        (POOL, 0),
        (POOL, 1),
        (POOL, 2),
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

/// A bind with no answer is `NotYet`: nothing is sent, and the next request
/// retires the unsent order before asking anew, reusing the bound reviewer.
#[tokio::test]
async fn a_bind_with_no_answer_is_not_yet_and_is_finished_later() {
    let (mut p, unit, ctx) = setup_landed().await;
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
    assert_ne!(request.body["step"], *id);
    let steps = decisions(&p, "review");
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].env.id, request.body["step"]);
    assert_eq!(steps[1].env.id, id);
    assert_eq!((asks(&p).len(), binds(&p).len()), (1, 1));
    assert_eq!(
        asks(&p)[0].env.about.as_ref().unwrap().step.as_ref(),
        Some(&id)
    );
    assert_eq!(not_yet(&ctx, "rel-1").await, why);
    assert_eq!(crate::open_binds(&ctx).await.0, Level::Ok);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// Settling an unanswered bind after `NotYet` via `evt.bridge.seat` or
/// `bind-again` retires the unsent order without sending `note.review`, so the
/// next request ID owns the single review.
#[tokio::test]
async fn a_bind_answered_not_yet_sends_no_note_when_the_bridge_catches_up() {
    for how in ["seat", "written", "voided"] {
        let (mut p, unit, ctx) = setup_landed().await;
        let m = wanted("rel-1", |_| ());
        let (first, request) = unanswered(&p, reply(&ctx, &m)).await;
        let why = of_refused(first, true);
        assert!(why.contains("did not answer the bind"), "{how}: {why}");
        assert!(asks(&p).is_empty(), "{how}");
        assert_eq!(crate::open_binds(&ctx).await.0, Level::Warn, "{how}");

        match how {
            "seat" => {
                bridge_wrote(&p, &request).await;
                let mut bound = event("bridge/evt.bridge.seat.v1.examples/ok/bound", 0);
                bound.env.id = "bound-73".into();
                bound.body["seat"] = request.body["worker"].clone();
                bound.body["role"] = json!("reviewer");
                bound.body["runtime"] = json!("codex");
                bound.body["family"] = json!("independent");
                bound.body["model"] = json!(NEON);
                bound.body["account"] = json!("codex-b");
                bound.body["task"] = json!({"repo":"demo","issue":U});
                bound.body["binding"] = json!({
                    "host":"host-b","number":1,"model":NEON,"account":"codex-b","level":"full"
                });
                inject(&p, &mut bound);
                for _ in 0..2 {
                    play(&ctx, &bound).await;
                }
                assert!(asks(&p).is_empty(), "{how}");
                assert_eq!(decisions(&p, "review").len(), 1, "{how}");
                assert_eq!(decisions(&p, "review")[0].env.id, request.body["step"]);
            }
            "written" => {
                bridge_wrote(&p, &request).await;
                p.clock.advance(chrono::Duration::seconds(300));
                let due = crate::binds_due(&p, &ctx, 1).await.remove(0);
                for _ in 0..2 {
                    play(&ctx, &due).await;
                }
                assert!(asks(&p).is_empty(), "{how}");
                assert_eq!(decisions(&p, "review").len(), 1, "{how}");
                assert_eq!(decisions(&p, "review")[0].env.id, request.body["step"]);
            }
            "voided" => {
                p.clock.advance(chrono::Duration::seconds(300));
                let due = crate::binds_due(&p, &ctx, 1).await.remove(0);
                tokio::join!(play(&ctx, &due), async {
                    p.hub.until(|_| binds(&p).len() == 2).await;
                    let void = binds(&p).pop().unwrap();
                    assert_eq!(void.body["void"], true);
                    let key = format!("doc.bridge.seat.worker.review.demo.{U}");
                    let bridge = p.connect("bridge.host-b");
                    bridge
                        .doc_create(
                            &key,
                            json!({
                                "seat":request.body["worker"],"repo":"demo","issue":U,
                                "bindings":[],"voided":[1]
                            }),
                        )
                        .await
                        .unwrap();
                    bridge
                        .answer(&void, Reply::done().body(&void.env.id))
                        .await
                        .unwrap();
                });
                assert!(asks(&p).is_empty(), "{how}");
                assert!(decisions(&p, "review").is_empty(), "{how}");
            }
            _ => unreachable!(),
        }

        assert_eq!(crate::open_binds(&ctx).await.0, Level::Ok, "{how}");
        assert_eq!(not_yet(&ctx, "rel-1").await, why, "{how}");
        assert!(asks(&p).is_empty(), "{how}");

        let answering = p.answer_requests(&unit).await;
        let id = accepted(&ctx, "rel-2").await;
        assert_ne!(request.body["step"], *id, "{how}");
        let (notes, steps) = (asks(&p), decisions(&p, "review"));
        assert_eq!(notes.len(), 1, "{how}");
        assert_eq!(
            notes[0].env.about.as_ref().unwrap().step.as_ref(),
            Some(&id),
            "{how}"
        );
        if how == "voided" {
            assert_eq!(steps.len(), 1, "{how}");
            assert_eq!(binds(&p).len(), 3, "{how}");
            assert_eq!(binds(&p)[2].body["number"], 2, "{how}");
        } else {
            assert_eq!(steps.len(), 2, "{how}");
            assert_eq!(binds(&p).len(), 1, "{how}");
        }
        assert_eq!(steps.last().unwrap().env.id, id, "{how}");
        assert!(answering.findings().is_empty(), "{how}");
        assert_eq!(p.check_published(&unit), Vec::<String>::new(), "{how}");
    }
}

#[tokio::test]
async fn a_writer_gap_can_only_be_cut_at_a_recorded_task_end() {
    for ended in [false, true] {
        let (p, unit, ctx, _) = setup_route(14, true, false).await;
        upgrade(&p, 20);
        let answering = p.answer_requests(&unit).await;
        let mut first = turn_between("earlier-write", MAIN, NEXT);
        first.body["family"] = json!("independent");
        first.body["model"] = json!(NEON);
        if first.env.model.is_some() {
            first.env.model = Some(NEON.into());
        }
        let mut opened = pr(0, "opened-with-files", NEXT, Some(12));
        inject(&p, &mut opened);
        inject(&p, &mut first);
        let closed = issue_of(&p, 12, "issue-closed");
        let mut history = vec![opened, first, closed.clone()];
        if ended {
            let mut end = closed.clone();
            end.env.kind = "evt.coordinator.decision".into();
            end.env.sender = "coordinator".into();
            end.env.v = 2;
            end.env.id = "prior-task-end".into();
            end.env.about.as_mut().unwrap().issue = Some(12);
            end.body = json!({"trigger":closed.place.seq,"rule":"task-end",
                "action":"closed","state":"applied","to":null,"candidates":[],
                "reason":"the earlier task ended"});
            inject(&p, &mut end);
            history.push(end);
        }
        history.push(issue_of(&p, 12, "issue-opened"));
        history.push(wrote(&p));
        let landing = landing(&p);
        play(&ctx, &landing).await;
        history.push(landing);
        timeline(&p, &history.iter().collect::<Vec<_>>()).await;
        play(&ctx, &issue(&p, "issue-opened")).await;

        if ended {
            accepted(&ctx, "rel-1").await;
            assert_eq!(asks(&p).len(), 1);
        } else {
            for _ in 0..2 {
                let why = of_refused(reply(&ctx, &wanted("rel-1", |_| ())).await, false);
                assert!(why.contains("gap"), "{why}");
            }
            assert!(binds(&p).is_empty());
            assert!(asks(&p).is_empty());
        }
        assert!(answering.findings().is_empty());
    }
}

/// The turns that are left have no gap, and yet do not show every writer.
#[tokio::test]
async fn a_lost_turn_leaves_the_writers_unknown() {
    let start = writer(0).body["start_head"].as_str().unwrap().to_owned();
    let (p, unit, ctx) = setup_with(14, vec![turn_between("first-40", MAIN, &start)]).await;
    let answering = p.answer_requests(&unit).await;
    let first = all(&p, "evt.bridge.turn").remove(0);
    assert_eq!(first.env.id, "first-40");
    let lost = expire(&ctx, [first.place.seq]);
    let why = of_refused(reply(&lost, &wanted("rel-1", |_| ())).await, false);
    assert!(why.contains("no longer holds each turn"), "{why}");
    assert!(asks(&p).is_empty());
    accepted(&ctx, "rel-2").await;
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_family_that_signed_the_head_off_does_not_review_it() {
    for (head, free) in [(HEAD, false), (MAIN, true)] {
        let mut signed = arch(0, head);
        signed.env.id = "signed-40".into();
        signed.body["family"] = json!("independent");
        let (p, unit, ctx) = setup_with(19, vec![signed]).await;
        let answering = p.answer_requests(&unit).await;
        // Of the policy, the rule for any other family alone.
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["review"]["rule"].as_array_mut().unwrap().remove(0);
        })
        .await;
        if free {
            accepted(&ctx, "rel-1").await;
        } else {
            let why = not_yet(&ctx, "rel-1").await;
            assert!(why.contains("no reviewer is free"), "{why}");
        }
        assert_eq!(asks(&p).len(), usize::from(free));
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn what_the_task_did_after_the_landing_is_no_part_of_the_change() {
    let (p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    // It leads to the same head from another one.
    let mut late = turn_between("late-40", MAIN, HEAD);
    inject(&p, &mut late);
    revise(&p, "state", "doc.state.timeline.demo.12", |d| {
        let row = rows(&[&late])[0].clone();
        d["rows"].as_array_mut().unwrap().push(row);
        d["folded"] = json!({"place":late.place.seq,"id":late.env.id});
    })
    .await;
    accepted(&ctx, "rel-1").await;
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_timeline_that_is_not_whole_is_not_yet() {
    let (p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    let key = "doc.state.timeline.demo.12";
    revise(&p, "state", key, |d| d["parts"] = json!(2)).await;
    let why = not_yet(&ctx, "rel-1").await;
    assert!(why.contains("yet to write the timeline"), "{why}");
    revise(&p, "state", key, |d| d["parts"] = json!(1)).await;
    accepted(&ctx, "rel-2").await;
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn the_forge_has_to_show_the_issue_open_after_the_closing_that_is_named() {
    let (p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    let other = wanted("rel-1", |e| e["env"]["about"]["issue"] = json!(74));
    let why = of_refused(reply(&ctx, &other).await, true);
    assert!(why.contains("the opening of demo#74 is not read"), "{why}");

    play(&ctx, &issue(&p, "issue-closed")).await;
    play(&ctx, &issue(&p, "issue-opened")).await;
    // The request names a later closing than the one that was read.
    let after = |id: &str, at: &str| {
        wanted(id, |e| {
            e["body"]["findings"] = json!([999_999]);
            e["body"]["closing"] = json!({"closed_at":at});
        })
    };
    let later = after("rel-2", "2026-12-20T09:00:00.000000001Z");
    let why = of_refused(reply(&ctx, &later).await, true);
    assert!(why.contains("are not read yet"), "{why}");
    assert!(asks(&p).is_empty());
    of_accepted(&reply(&ctx, &after("rel-3", CLOSED_AT)).await);
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_receipt_for_another_head_does_not_answer_the_review() {
    let (p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    let first = accepted(&ctx, "rel-1").await;
    bridge_wrote(&p, &binds(&p)[0]).await;
    play(&ctx, &answers_other(&p, &asks(&p)[0])).await;
    assert_eq!(accepted(&ctx, "rel-2").await, first);
    play(&ctx, &answers(&p, &asks(&p)[0], "clean")).await;
    assert_ne!(accepted(&ctx, "rel-3").await, first);
    assert_eq!(asks(&p).len(), 2);
    assert!(answering.findings().is_empty());
}

/// The rules change while the bind has no answer. The reviewer that they no
/// longer offer gets no note.
#[tokio::test]
async fn a_pick_that_was_not_sent_is_made_again_under_new_rules() {
    let (p, unit, ctx) = setup_landed().await;
    let m = wanted("rel-1", |_| ());
    let (first, request) = unanswered(&p, reply(&ctx, &m)).await;
    of_refused(first, true);
    assert_eq!(request.body["model"], NEON);
    withdraw(&p, NEON).await;
    // The bridge made its number void.
    bridge_wrote(&p, &request).await;
    let key = format!("doc.bridge.seat.worker.review.demo.{U}");
    let void = |d: &mut Value| d["bindings"][0]["void"] = json!(true);
    revise(&p, "bridge.host-b", &key, void).await;

    let answering = p.answer_requests(&unit).await;
    let id = accepted(&ctx, "rel-2").await;
    let steps = decisions(&p, "review");
    assert_eq!((steps.len(), asks(&p).len()), (1, 1));
    assert_eq!(steps[0].env.id, id);
    assert_ne!(steps[0].body["binding"]["model"], NEON);
    assert!(answering.findings().is_empty());
}

/// A receipt for the first note comes while the bind of another reviewer has no
/// answer. That bind is settled, so it holds back no later one.
#[tokio::test]
async fn a_late_receipt_settles_the_bind_that_was_to_replace_its_reviewer() {
    let (p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    let first = accepted(&ctx, "rel-1").await;
    bridge_wrote(&p, &binds(&p)[0]).await;
    drop(answering);
    withdraw(&p, NEON).await;
    let ask = asks(&p).remove(0);
    let crash = turn_of(&p, "failed", "crash-1", &ask);
    let ((), request) = unanswered(&p, play(&ctx, &crash)).await;
    assert_ne!(request.body["model"], NEON);
    assert_eq!((binds(&p).len(), asks(&p).len()), (2, 1));

    let mut binding = request.body.clone();
    binding.as_object_mut().unwrap().remove("worker");
    binding["void"] = json!(true);
    let key = format!("doc.bridge.seat.worker.review.demo.{U}");
    revise(&p, "bridge.host-b", &key, |d| {
        d["bindings"].as_array_mut().unwrap().push(binding);
    })
    .await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &answers(&p, &ask, "clean")).await;
    assert_eq!(asks(&p).len(), 1);
    assert_ne!(accepted(&ctx, "rel-2").await, first);
    assert_eq!((binds(&p).len(), asks(&p).len()), (3, 2));
    assert!(answering.findings().is_empty());
}

/// The bridge wrote the bind of the pick that is given up, so its decision goes
/// on record. Its note does not go out, wherever that is cut.
#[tokio::test]
async fn a_pick_that_was_bound_and_given_up_gets_no_note_after_a_cut() {
    for (point, after) in [
        (POOL, 0),
        (POOL, 1),
        (POOL, 2),
        (POOL, 3),
        (POOL, 4),
        ("evt.coordinator.decision", 0),
        ("evt.coordinator.decision", 1),
    ] {
        let at = format!("{point} {after}");
        let (p, unit, ctx) = setup_landed().await;
        let m = wanted("rel-1", |_| ());
        let (first, request) = unanswered(&p, reply(&ctx, &m)).await;
        of_refused(first, true);
        withdraw(&p, NEON).await;
        bridge_wrote(&p, &request).await;

        let answering = p.answer_requests(&unit).await;
        p.hub.cut(point, after);
        let id = accepted(&ctx, "rel-2").await;
        let (steps, notes) = (decisions(&p, "review"), asks(&p));
        assert_eq!((steps.len(), notes.len()), (2, 1), "{at}");
        assert_eq!(steps[0].body["binding"]["model"], NEON, "{at}");
        assert_ne!(steps[1].body["binding"]["model"], NEON, "{at}");
        assert!(steps[1].body.get("supersedes").is_none(), "{at}");
        assert_eq!(steps[1].env.id, id, "{at}");
        let step = notes[0].env.about.as_ref().unwrap().step.as_ref();
        assert_eq!(step, Some(&id), "{at}");
        assert!(answering.findings().is_empty(), "{at}");
    }
}

/// EVT lost the landing, and the task of the change was opened again since.
#[tokio::test]
async fn a_lost_landing_of_an_earlier_life_is_known_by_its_id() {
    let (p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    let landed = all(&p, "evt.lander.landed").remove(0);
    let opened = issue_of(&p, 12, "issue-opened");
    revise(&p, "state", "doc.state.timeline.demo.12", |d| {
        let row = rows(&[&opened])[0].clone();
        d["rows"].as_array_mut().unwrap().push(row);
        d["folded"] = json!({"place":opened.place.seq,"id":opened.env.id});
    })
    .await;
    let lost = expire(&ctx, [landed.place.seq]);
    // It can be of another change, whose landing state has yet to read.
    let why = not_yet(&lost, "rel-1").await;
    assert!(why.contains("yet to read its landing"), "{why}");
    let doc = json!({"repo":"demo","number":40,"head":HEAD,"closed":true,
        "landed":{"merge":landed.body["merge"]["merge_commit"]},
        "folded":{"place":landed.place.seq,"id":landed.env.id}});
    let state = p.connect("state");
    state.doc_create("doc.state.pr.demo.40", doc).await.unwrap();
    let why = of_refused(reply(&lost, &wanted("rel-2", |_| ())).await, false);
    assert!(why.contains("no longer holds its landing"), "{why}");
    assert!(asks(&p).is_empty());
    assert!(answering.findings().is_empty());
}

/// The life that landed has no labels, so the strictest review does.
#[tokio::test]
async fn labels_of_an_earlier_life_do_not_choose_the_reviewer() {
    let mut labelled = event("forge/evt.forge.issue.v1.examples/ok/labelled", 0);
    labelled.env.id = "labelled-12".into();
    labelled.env.about.as_mut().unwrap().repo = Some("demo".into());
    labelled.body["number"] = json!(12);
    labelled.body["labels"] = json!([11, 14]);
    labelled.body["names"] = json!(["complexity:simple", "risk:low"]);
    let mut opened = labelled.clone();
    opened.env.id = "opened-12".into();
    opened.body = json!({"kind":"issue-opened","number":12});
    let (p, unit, ctx) = setup_with(14, vec![labelled, opened]).await;
    let answering = p.answer_requests(&unit).await;
    accepted(&ctx, "rel-1").await;
    // The policy has this path for the class `complex` alone.
    let step = decisions(&p, "review").remove(0);
    assert!(reason(&step).contains("path neon "), "{}", reason(&step));
    assert!(answering.findings().is_empty());
}

/// The closing is read after the opening that followed it, so it ended nothing.
#[tokio::test]
async fn a_closing_that_ended_no_life_is_not_yet() {
    let (p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    let closed = issue(&p, "issue-closed");
    play(&ctx, &issue(&p, "issue-opened")).await;
    play(&ctx, &closed).await;
    let after = |id: &str| {
        wanted(id, |e| {
            e["body"]["findings"] = json!([999_999]);
            e["body"]["closing"] = json!({"closed_at":CLOSED_AT});
        })
    };
    let why = of_refused(reply(&ctx, &after("rel-1")).await, true);
    assert!(why.contains("no new life of it began"), "{why}");
    assert!(binds(&p).is_empty());
    play(&ctx, &issue(&p, "issue-closed")).await;
    play(&ctx, &issue(&p, "issue-opened")).await;
    of_accepted(&reply(&ctx, &after("rel-2")).await);
    assert_eq!(binds(&p)[0].body["again"], true);
    assert!(answering.findings().is_empty());
}

/// The operator's repeat is saved and cut before its note. A receipt for another
/// head does not answer the review, so the repeat still goes out.
#[tokio::test]
async fn a_receipt_for_another_head_does_not_stop_a_repeat() {
    let (p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    let first = accepted(&ctx, "rel-1").await;
    bridge_wrote(&p, &binds(&p)[0]).await;
    let ask = asks(&p).remove(0);
    over(&p, &ask).await;
    queued(&p, 500, U).await;
    let mut step = request("ov-1", U, json!({"step":"review"}));
    step.body["item"] = json!({"repo":"demo","issue":U,"pr":40,"head":HEAD});
    let cut = Dispatch {
        notes: Arc::new(crate::step::CutNote(false)),
        ..service()
    };
    let why = refusal(super::super::ask_again::take(&cut, &ctx, &step).await);
    assert!(why.contains("no outcome"), "{why}");
    assert_eq!(asks(&p).len(), 1);
    play(&ctx, &answers_other(&p, &ask)).await;
    assert_eq!(asks(&p).len(), 2);
    assert_ne!(accepted(&ctx, "rel-2").await, first);
    assert_eq!(asks(&p).len(), 2);
    assert!(answering.findings().is_empty());
}

/// The retry of a landed change's review was planned and cut before its
/// decision. Its account then runs out, signs out or loses its place with no
/// edit to the rules.
#[tokio::test]
async fn an_unsent_retry_is_planned_again_when_its_reviewer_is_lost_under_the_same_rules() {
    for cause in ["spent", "signed-out", "taken"] {
        for next in [false, true] {
            let at = format!("{cause} {next}");
            let (p, unit, ctx) = setup_landed().await;
            if next {
                quota::another_reviewer(&p, &ctx).await;
            }
            if cause == "taken" {
                revise(&p, "rules", "doc.rules.rules", |r| {
                    r["accounts"]["codex-b"]["workers"] = json!(1);
                })
                .await;
            }
            let answering = p.answer_requests(&unit).await;
            accepted(&ctx, "rel-1").await;
            bridge_wrote(&p, &binds(&p)[0]).await;
            let first = asks(&p).remove(0);
            let crash = turn_of(&p, "failed", "crash-1", &first);
            p.hub.cut("evt.coordinator.decision", 0);
            let cut = service().handle(&ctx, &crash).await;
            assert!(matches!(cut, Handled::Stuck(_)), "{at} {cut:?}");
            let row = row::saved(&ctx).await;
            let order = &row["routing"]["review"];
            assert_eq!(order["sent"], false, "{at}");
            assert_eq!(order["intent"]["action"], "review", "{at}");
            let before = ctx.hub.doc_get("doc.rules.rules").await.unwrap().unwrap();
            assert_eq!(order["revision"], json!(before.revision), "{at}");
            assert_eq!((asks(&p).len(), binds(&p).len()), (1, 1), "{at}");

            match cause {
                "spent" => {
                    let (key, _) = quota::reading(&ctx, "codex-b").await;
                    revise(&p, "usage", &key, |r| r["limit_reached"] = json!("primary")).await;
                }
                "signed-out" => {
                    let mut out = read_login(50, "host-b", "codex-b", false);
                    inject(&p, &mut out);
                    play(&ctx, &out).await;
                }
                "taken" => {
                    let doc = json!({
                        "seat": {"kind":"worker","role":"review","repo":"other","issue":88},
                        "repo": "other",
                        "issue": 88,
                        "bindings": [{
                            "number": 1,
                            "host": "host-b",
                            "account": "codex-b",
                            "model": NEON
                        }]
                    });
                    let key = "doc.bridge.seat.worker.review.other.88";
                    let bridge = p.connect("bridge.host-b");
                    bridge.doc_create(key, doc).await.unwrap();
                }
                _ => unreachable!(),
            }
            let after = ctx.hub.doc_get("doc.rules.rules").await.unwrap().unwrap();
            assert_eq!(after.revision, before.revision, "{at}");

            play(&ctx, &crash).await;
            if next {
                assert_eq!((asks(&p).len(), binds(&p).len()), (2, 2), "{cause}");
                assert_eq!(binds(&p)[1].body["account"], "codex-c", "{cause}");
                let steps = decisions(&p, "review");
                assert_eq!(steps.len(), 2, "{cause}");
                assert_eq!(steps[1].body["binding"]["account"], "codex-c", "{cause}");
                assert_eq!(steps[1].body["supersedes"], steps[0].env.id, "{cause}");
            } else {
                assert_eq!((asks(&p).len(), binds(&p).len()), (1, 1), "{cause}");
                // Other rules park too, but only a wait says what for.
                let mut parked = decisions(&p, "park");
                parked.retain(|m| m.body.get("for").is_some());
                let words: Vec<_> = parked.iter().map(|m| &m.body["for"]).collect();
                match cause {
                    "spent" => assert_eq!(words, ["allowance"]),
                    "taken" => assert_eq!(words, ["room"]),
                    _ => {
                        assert!(words.is_empty(), "{words:?}");
                        let said = decisions(&p, "escalate");
                        assert_eq!(said.len(), 1);
                        let why = reason(&said[0]);
                        assert!(why.contains("signed-out"), "{why}");
                    }
                }
                let waits = usize::from(cause != "taken");
                assert_eq!(quota::waiting(&ctx).await, waits, "{cause}");
            }
            assert!(answering.findings().is_empty(), "{at}");
        }
    }
}

/// Nothing else waits, and no event tells of the reviewer that left. The retry is the
/// task's review order, so the room that a parked task leaves is offered to it (#7194).
#[tokio::test]
async fn a_retry_that_waits_for_room_goes_out_when_another_task_is_parked() {
    let (p, unit, ctx) = setup_landed().await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["accounts"]["codex-b"]["workers"] = json!(1);
    })
    .await;
    let answering = p.answer_requests(&unit).await;
    accepted(&ctx, "rel-1").await;
    bridge_wrote(&p, &binds(&p)[0]).await;
    let first = asks(&p).remove(0);
    let crash = turn_of(&p, "failed", "crash-1", &first);
    p.hub.cut("evt.coordinator.decision", 0);
    let cut = service().handle(&ctx, &crash).await;
    assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
    let other = "doc.bridge.seat.worker.review.other.88";
    let doc = json!({"seat":{"kind":"worker","role":"review","repo":"other","issue":88},
        "repo":"other","issue":88,
        "bindings":[{"number":1,"host":"host-b","account":"codex-b","model":NEON}]});
    let bridge = p.connect("bridge.host-b");
    bridge.doc_create(other, doc).await.unwrap();
    play(&ctx, &crash).await;
    let parked = decisions(&p, "park");
    assert!(parked.iter().any(|m| m.body["for"] == "room"));
    assert_eq!(asks(&p).len(), 1);

    revise(&p, "bridge.host-b", other, |d| d["cleared"] = json!(true)).await;
    implementor(&p, 11).await;
    let over = turn(&p, "ended", "over-11", |m| {
        m.env.about.as_mut().unwrap().issue = Some(11);
        m.body["seat"]["issue"] = json!(11);
        m.body["task"]["issue"] = json!(11);
    });
    play(&ctx, &over).await;
    assert_eq!(asks(&p).len(), 2);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn landed_pick_uses_one_policy_even_when_the_rules_move() {
    for review in [false, true] {
        let (p, unit, ctx) = setup_with(19, Vec::new()).await;
        let answering = p.answer_requests(&unit).await;
        let rules = p.connect("rules");
        let key = "doc.rules.rules";
        let mut before = rules.doc_get(key).await.unwrap().unwrap();
        let old = before.revision.0;
        let racing = altered::during(
            &ctx,
            |name, revision| name == "doc.rules.rules" && revision.is_number(),
            Box::pin(async move {
                if review {
                    before.value["review"]["rule"][0]["path"][0]["stage"][0]["reviewer"] =
                        json!("carbon");
                } else {
                    before.value["tester"]["slots"]["host-a"] = json!(7);
                    before.value["stall_limits"]["not_run_wait"] = json!("1m");
                    before.value["stall_limits"]["not_run_tries"] = json!(5);
                }
                rules
                    .doc_update(key, before.value, before.revision)
                    .await
                    .unwrap();
            }),
        );
        accepted(&racing, "rel-1").await;
        let new = ctx.hub.doc_get(key).await.unwrap().unwrap().revision.0;
        assert_ne!(new, old);
        let steps = decisions(&p, "review");
        assert_eq!(steps.len(), 1);
        let (revision, model) = if review { (new, CARBON) } else { (old, NEON) };
        assert_eq!(steps[0].body["binding"]["model"], model);
        assert!(
            steps[0].body["reason"]
                .as_str()
                .unwrap()
                .starts_with(&format!("rules r{revision}:"))
        );
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn post_landing_escalation_records_escalate_wait() {
    use hgl_ai_kit::wait::{Debtor, Then};
    let (p, unit, ctx) = setup_landed().await;
    let answering = p.answer_requests(&unit).await;
    accepted(&ctx, "rel-1").await;
    bridge_wrote(&p, &binds(&p)[0]).await;
    let first = asks(&p).remove(0);

    let mut out = read_login(50, "host-b", "codex-b", false);
    inject(&p, &mut out);
    play(&ctx, &out).await;

    let crash = turn_of(&p, "failed", "crash-1", &first);
    play(&ctx, &crash).await;

    let escalations = all(&p, "note.escalate");
    assert_eq!(escalations.len(), 1);
    let w = crate::waiting::wait_of(&ctx, "demo", U).await.unwrap();
    assert_eq!(w.on, "escalate");
    assert_eq!(w.then, Then::Alarm);
    assert_eq!(
        w.owed_by,
        Debtor::Seat(escalations[0].env.recipient().unwrap())
    );
    assert!(answering.findings().is_empty());
}
