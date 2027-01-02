//! The end of a task gives its room to the ones that were refused for want
//! of it, which have no event of their own (#3407).
use super::*;

const FIRST: u64 = 2385;

/// Label another task. State has its row before the event is given.
pub(super) async fn label(
    p: &Player,
    m: &Message,
    seq: u64,
    (repo, issue): (&str, u64),
) -> Message {
    let mut m = m.clone();
    m.place.seq = seq;
    m.env.id = format!("labelled-{issue}");
    m.body["number"] = json!(issue);
    m.env.about.as_mut().unwrap().repo = Some(repo.into());
    let state = p.connect("state");
    let first = state.doc_get("doc.state.task.ready").await.unwrap();
    let mut row = first.unwrap().value;
    row["repo"] = json!(repo);
    row["issue"] = json!(issue);
    row["folded"] = json!({"place":seq,"id":m.env.id});
    let key = format!("doc.state.task.{repo}.{issue}");
    state.doc_create(&key, row).await.unwrap();
    m
}

pub(super) fn end(m: &Message, seq: u64, landed: bool) -> Message {
    let mut end = m.clone();
    end.place.seq = seq;
    end.env.id = format!("end-of-first-{seq}");
    if landed {
        let e = example("lander/evt.lander.landed.v1.examples/ok/by-rules.json");
        end.env.kind = "evt.lander.landed".into();
        end.env.sender = "lander".into();
        end.body = e["body"].clone();
        let about = end.env.about.as_mut().unwrap();
        about.issue = Some(FIRST);
        about.head = Some("0e9d8c7b6a5f4e3d2c1b0a99887766554433221f".into());
    } else {
        end.body = json!({"kind":"issue-closed","number":FIRST,
            "closed_at":"2026-12-18T10:00:00Z"});
    }
    end
}

/// The tasks that were given to a worker, in order.
pub(super) fn assigned(p: &Player) -> Vec<u64> {
    let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    sent.filter(|m| m.env.kind == "note.assign")
        .map(|m| m.env.about.unwrap().issue.unwrap())
        .collect()
}
fn parked(p: &Player) -> usize {
    let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    sent.filter(|m| m.body["action"] == "park").count()
}

/// What each park says that its task waits for, in order.
pub(super) fn waits_for(p: &Player) -> Vec<Value> {
    let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    sent.filter(|m| m.body["action"] == "park")
        .map(|m| m.body["for"].clone())
        .collect()
}

/// N is 1: the first task has its worker, and two more were refused.
pub(super) async fn full() -> (Player, UnitToml, Ctx, Message) {
    full_with("hgl-ai").await
}

/// The last one, 66, is of this repository.
pub(super) async fn full_with(repo: &str) -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, m) = setup().await;
    assert_eq!(m.body["number"], FIRST);
    roomy(&p, 1).await;
    let answering = p.answer_requests(&unit).await;
    let others = [
        label(&p, &m, 2, ("hgl-ai", 77)).await,
        label(&p, &m, 3, (repo, 66)).await,
    ];
    for m in [&m, &others[0], &others[1]] {
        assert_eq!(dispatch().handle(&ctx, m).await, Handled::Done);
    }
    assert_eq!((assigned(&p), parked(&p)), (vec![FIRST], 2));
    assert_eq!(waits_for(&p), ["room", "room"]);
    assert!(answering.findings().is_empty());
    (p, unit, ctx, m)
}

/// Rules under which N alone limits the tasks in hand.
pub(super) async fn roomy(p: &Player, n: u64) {
    revise(p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(n);
        // Either family can review, so N alone is short.
        let offers = r["mix"][0]["models"].clone();
        for row in r["mix"].as_array_mut().unwrap() {
            row["models"] = offers.clone();
        }
        r["dispatch_hold"]["holds"] = json!([]);
        for a in r["accounts"].as_object_mut().unwrap().values_mut() {
            a["workers"] = json!(9);
            a.as_object_mut().unwrap().remove("models");
        }
    })
    .await;
}

#[tokio::test]
async fn an_end_admits_the_task_that_has_waited_longest() {
    for landed in [true, false] {
        let (mut p, unit, ctx, m) = full().await;
        // `coordinator why` shows this reason, with the task that has the place.
        let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
        for park in sent.filter(|m| m.body["action"] == "park") {
            let why = park.body["reason"].as_str().unwrap();
            assert!(why.contains("tasks in hand: 1 of 1 (hgl-ai#2385)"), "{why}");
        }
        let answering = p.answer_requests(&unit).await;
        let end = end(&m, 9, landed);
        assert_eq!(dispatch().handle(&ctx, &end).await, Handled::Done);
        assert_eq!(assigned(&p), [FIRST, 77]);
        // The third still waits, and its refusal is not said again.
        let before = p.hub.stored().len();
        assert_eq!(dispatch().handle(&ctx, &end).await, Handled::Done);
        assert_eq!(p.hub.stored().len(), before);
        // More room by the rules is room too.
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["tasks_in_hand"] = json!(2);
        })
        .await;
        let e = example("rules/evt.rules.changed.v1.examples/ok/set.json");
        let e = serde_json::to_vec(&e).unwrap();
        let changed = Message::decode(&e, Place::new("EVT", 10)).unwrap();
        assert_eq!(dispatch().handle(&ctx, &changed).await, Handled::Done);
        assert_eq!(assigned(&p), [FIRST, 77, 66]);
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// The owner's rule of 2026-12-24 (#4401). The bridge starts the turn of the
/// answer by itself, so the task is in hand again at once. A question that
/// another seat asked of the task is the same (#4570).
#[tokio::test]
async fn a_task_that_waits_for_the_owner_lends_its_place_until_the_answer() {
    for own in [true, false] {
        lends_its_place(own).await;
    }
}

async fn lends_its_place(own: bool) {
    use super::question::{answer, ask};
    const Q: &str = "q-0123abcd";
    let (p, unit, ctx, m) = full().await;
    let answering = p.answer_requests(&unit).await;
    let mut binding = bind_requests(&p)[0].body.clone();
    let worker = binding.as_object_mut().unwrap().remove("worker").unwrap();
    let asks = if own {
        json!([{"id":Q,"kind":"question"}])
    } else {
        ask(&p, Q, Some("hgl-ai#2385")).await;
        json!([])
    };
    let doc = json!({"seat":worker,"repo":"hgl-ai","issue":FIRST,"bindings":[binding],
        "asks":asks});
    let bridge = p.connect("bridge.host-a");
    bridge.doc_create(IMPL_DOC, doc).await.unwrap();
    // The turn that asked is over.
    let mut over = example("bridge/evt.bridge.turn.v2.examples/ok/ended.json");
    over["body"]["seat"] = worker;
    over["body"]["task"] = json!({"repo":"hgl-ai","issue":FIRST});
    over["env"]["about"] = over["body"]["task"].clone();
    let over = serde_json::to_vec(&over).unwrap();
    let over = Message::decode(&over, Place::new("EVT", 9)).unwrap();
    for _ in 0..2 {
        assert_eq!(dispatch().handle(&ctx, &over).await, Handled::Done);
        assert_eq!(assigned(&p), [FIRST, 77], "{own}");
    }

    // The answer is there. The first task works again beside the second.
    if !own {
        answer(&p, Q, "answered").await;
    }
    let running = example("bridge/doc.bridge.seat.v2.examples/ok/worker-running.json");
    revise(&p, "bridge.host-a", IMPL_DOC, |d| {
        d["asks"] = json!([]);
        d["turn"] = running["turn"].clone();
    })
    .await;
    // So the end of the second makes no room for the third.
    let mut second = end(&m, 12, false);
    second.body["number"] = json!(77);
    assert_eq!(dispatch().handle(&ctx, &second).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST, 77]);
    // Neither is lost: the first still ends, and the third then starts.
    let first = end(&m, 13, false);
    assert_eq!(dispatch().handle(&ctx, &first).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST, 77, 66]);
    assert!(answering.findings().is_empty());
}

/// The first task has its worker, and one review at a time has room. The author is
/// of one family, and the only reviewer's account of the other.
async fn one_review_place() -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, m) = setup().await;
    roomy(&p, 9).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        let codex = json!([{"model":"gpt-6.2-sol","accounts":["codex-b"]}]);
        for row in r["mix"].as_array_mut().unwrap() {
            if row["role"] == "impl" {
                row["models"].as_array_mut().unwrap().truncate(1);
            } else {
                row["models"] = codex.clone();
            }
        }
        // The designer's seat has the other one.
        r["accounts"]["codex-b"]["workers"] = json!(2);
    })
    .await;
    let answering = p.answer_requests(&unit).await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST]);
    assert!(answering.findings().is_empty());
    (p, unit, ctx, m)
}

/// The bridge's document of the first task's worker, with this put in.
async fn first_seat(p: &Player, with: Value) {
    let mut binding = bind_requests(p)[0].body.clone();
    binding.as_object_mut().unwrap().remove("worker");
    seat_doc(p, FIRST, json!([binding]), with).await;
}

fn first_turn_over(seq: u64) -> Message {
    let mut over = example("bridge/evt.bridge.turn.v2.examples/ok/ended.json");
    over["body"]["seat"]["repo"] = json!("hgl-ai");
    over["body"]["seat"]["issue"] = json!(FIRST);
    over["body"]["task"] = json!({"repo":"hgl-ai","issue":FIRST});
    over["env"]["about"] = over["body"]["task"].clone();
    let over = serde_json::to_vec(&over).unwrap();
    Message::decode(&over, Place::new("EVT", seq)).unwrap()
}

fn last_park(p: &Player) -> String {
    let mut sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    let last = sent.rfind(|m| m.body["action"] == "park").unwrap();
    last.body["reason"].as_str().unwrap().to_owned()
}

/// A turn that leaves nothing asked for parks its task, and the room that was kept
/// for its review goes to the task that waits (#7194).
#[tokio::test]
async fn a_task_keeps_a_review_place_only_until_it_is_parked() {
    let (p, unit, ctx, m) = one_review_place().await;
    let running = example("bridge/doc.bridge.seat.v2.examples/ok/worker-running.json");
    first_seat(&p, json!({"turn":running["turn"]})).await;
    assign_over(&p).await;
    let answering = p.answer_requests(&unit).await;
    let next = label(&p, &m, 2, ("hgl-ai", 77)).await;
    assert_eq!(dispatch().handle(&ctx, &next).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST]);
    let why = last_park(&p);
    assert!(
        why.contains("held for hgl-ai#2385 review-final (in work)"),
        "{why}"
    );

    revise(&p, "bridge.host-a", IMPL_DOC, |d| {
        d.as_object_mut().unwrap().remove("turn");
    })
    .await;
    let over = first_turn_over(9);
    for _ in 0..2 {
        assert_eq!(dispatch().handle(&ctx, &over).await, Handled::Done);
        assert_eq!(assigned(&p), [FIRST, 77]);
    }
    assert!(answering.findings().is_empty());
}

/// Its author is idle in each case.
#[tokio::test]
async fn an_idle_author_keeps_a_review_place_for_a_note_or_a_ready() {
    for (ready, held, want) in [
        (false, false, Some("(in work)")),
        // A hold keeps the turn of its note from starting.
        (false, true, None),
        (true, false, Some("(review asked for)")),
    ] {
        let (p, unit, ctx, m) = one_review_place().await;
        first_seat(&p, json!({})).await;
        let answering = p.answer_requests(&unit).await;
        if ready {
            let mut m = example("roles/evt.roles.ready.v1.examples/ok/v3-no-authors.json");
            m["env"]["about"] = json!({"repo":"hgl-ai","issue":FIRST,
                "head":"0e9d8c7b6a5f4e3d2c1b0a99887766554433221f"});
            let m = serde_json::to_vec(&m).unwrap();
            let m = Message::decode(&m, Place::new("EVT", 2)).unwrap();
            assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        }
        if held {
            revise(&p, "rules", "doc.rules.rules", |r| {
                r["dispatch_hold"]["holds"] = json!([{"covers":
                    {"kind":"task","task":{"repo":"hgl-ai","issue":FIRST}}}]);
            })
            .await;
        }
        let next = label(&p, &m, 3, ("hgl-ai", 77)).await;
        assert_eq!(dispatch().handle(&ctx, &next).await, Handled::Done);
        if let Some(want) = want {
            assert_eq!(assigned(&p), [FIRST]);
            let why = last_park(&p);
            let want = format!("held for hgl-ai#2385 review-final {want}");
            assert!(why.contains(&want), "{why}");
        } else {
            assert_eq!(assigned(&p), [FIRST, 77]);
        }
        assert!(answering.findings().is_empty());
    }
}

/// The first task's assign was taken up by a turn.
async fn assign_over(p: &Player) {
    let mut note = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    let note = note.find(|m| m.env.kind == "note.assign");
    super::step::over(p, &note.unwrap()).await;
}

/// The bridge writes the turn in the seat's document, and then the end of its note.
/// Both come after the seats were read, and before the note is.
#[tokio::test]
async fn a_turn_that_starts_while_the_places_are_read_keeps_its_review_place() {
    let (p, unit, ctx, m) = one_review_place().await;
    first_seat(&p, json!({})).await;
    let next = label(&p, &m, 2, ("hgl-ai", 77)).await;
    let answering = p.answer_requests(&unit).await;
    let p = std::sync::Arc::new(p);
    let starts = {
        let p = p.clone();
        async move {
            let running = example("bridge/doc.bridge.seat.v2.examples/ok/worker-running.json");
            revise(&p, "bridge.host-a", IMPL_DOC, |d| {
                d["turn"] = running["turn"].clone();
            })
            .await;
            assign_over(&p).await;
        }
    };
    let ctx = super::review::routing::altered::during(
        &ctx,
        |name, read| name.starts_with("doc.bridge.note.") && read.is_null(),
        Box::pin(starts),
    );
    assert_eq!(dispatch().handle(&ctx, &next).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST]);
    let why = last_park(&p);
    assert!(why.contains("review-final (in work)"), "{why}");
    assert!(answering.findings().is_empty());
}

/// The end of a turn sees the hold on the next note as an admission does.
#[tokio::test]
async fn a_turn_that_ends_under_a_hold_gives_its_review_place_away() {
    let (p, unit, ctx, m) = one_review_place().await;
    first_seat(&p, json!({})).await;
    let answering = p.answer_requests(&unit).await;
    let next = label(&p, &m, 2, ("hgl-ai", 77)).await;
    assert_eq!(dispatch().handle(&ctx, &next).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST]);
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["dispatch_hold"]["holds"] = json!([{"covers":
            {"kind":"task","task":{"repo":"hgl-ai","issue":FIRST}}}]);
    })
    .await;
    assert_eq!(
        dispatch().handle(&ctx, &first_turn_over(9)).await,
        Handled::Done
    );
    assert_eq!(assigned(&p), [FIRST, 77]);
    assert!(answering.findings().is_empty());
}

/// The first task's pull request at this head.
fn first_pull(seq: u64, kind: &str, head: &str, push: Option<u64>) -> Message {
    let mut m = example(&format!("forge/evt.forge.pr.v1.examples/ok/{kind}.json"));
    m["env"]["id"] = json!(format!("pull-{seq}"));
    m["env"]["about"] = json!({"repo":"hgl-ai","issue":FIRST,"pr":40,"head":head});
    if let Some(push) = push {
        m["body"]["push"] = json!(push);
    }
    let m = serde_json::to_vec(&m).unwrap();
    Message::decode(&m, Place::new("EVT", seq)).unwrap()
}

/// A Ready can come before the forge states its push. One that the pull request has
/// moved on from asks for nothing, also where an update of the old head comes late.
#[tokio::test]
async fn a_ready_keeps_its_review_place_until_the_forge_states_its_push() {
    const OLD: &str = "0e9d8c7b6a5f4e3d2c1b0a99887766554433221f";
    const NEW: &str = "7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c2d1e0f9a8b";
    for (moved_on, late) in [(false, false), (true, false), (true, true)] {
        let (p, unit, ctx, m) = one_review_place().await;
        first_seat(&p, json!({})).await;
        assign_over(&p).await;
        let answering = p.answer_requests(&unit).await;
        let mut ready = example("roles/evt.roles.ready.v1.examples/ok/v3-no-authors.json");
        let head = if moved_on { OLD } else { NEW };
        ready["env"]["about"] = json!({"repo":"hgl-ai","issue":FIRST,"pr":40,"head":head});
        let ready = serde_json::to_vec(&ready).unwrap();
        let mut events = vec![
            first_pull(2, "opened", OLD, None),
            Message::decode(&ready, Place::new("EVT", 3)).unwrap(),
        ];
        if moved_on {
            events.push(first_pull(4, "synchronized", NEW, Some(9)));
        }
        if late {
            events.push(first_pull(5, "synchronized", OLD, Some(8)));
        }
        for m in &events {
            assert_eq!(dispatch().handle(&ctx, m).await, Handled::Done);
        }
        let next = label(&p, &m, 6, ("hgl-ai", 77)).await;
        assert_eq!(dispatch().handle(&ctx, &next).await, Handled::Done);
        if moved_on {
            assert_eq!(assigned(&p), [FIRST, 77], "{late}");
        } else {
            assert_eq!(assigned(&p), [FIRST]);
            let why = last_park(&p);
            assert!(why.contains("review-final (review asked for)"), "{why}");
        }
        assert!(answering.findings().is_empty());
    }
}

/// The first refusal says `room`, which keeps the task from the owner. Once
/// that is not what it waits for, it must say so (#3886).
#[tokio::test]
async fn a_waiting_task_says_once_that_it_needs_the_owner_now() {
    let (mut p, unit, ctx, _) = full().await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(3);
        for a in r["accounts"].as_object_mut().unwrap().values_mut() {
            a["workers"] = json!(0);
        }
    })
    .await;
    let e = example("rules/evt.rules.changed.v1.examples/ok/set.json");
    let e = serde_json::to_vec(&e).unwrap();
    for seq in [10, 10, 11] {
        let mut changed = Message::decode(&e, Place::new("EVT", seq)).unwrap();
        changed.env.id = format!("rules-{seq}");
        assert_eq!(dispatch().handle(&ctx, &changed).await, Handled::Done);
        assert_eq!(waits_for(&p), ["room", "room", "owner", "owner"], "{seq}");
    }
    assert_eq!(assigned(&p), [FIRST]);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// Other rules can change what a task waits for while N stays full.
#[tokio::test]
async fn a_full_n_does_not_keep_an_old_word() {
    let (mut p, unit, ctx, _) = full().await;
    let e = example("rules/evt.rules.changed.v1.examples/ok/set.json");
    let e = serde_json::to_vec(&e).unwrap();
    let mut want = vec!["room", "room"];
    for (seq, workers, word) in [(10, 0, "owner"), (11, 9, "room"), (12, 9, "")] {
        revise(&p, "rules", "doc.rules.rules", |r| {
            for a in r["accounts"].as_object_mut().unwrap().values_mut() {
                a["workers"] = json!(workers);
            }
        })
        .await;
        if !word.is_empty() {
            want.extend([word, word]);
        }
        let mut changed = Message::decode(&e, Place::new("EVT", seq)).unwrap();
        changed.env.id = format!("rules-{seq}");
        for _ in 0..2 {
            assert_eq!(dispatch().handle(&ctx, &changed).await, Handled::Done);
            assert_eq!(waits_for(&p), want, "{seq}");
        }
    }
    assert_eq!(assigned(&p), [FIRST]);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn one_end_can_admit_several_in_label_order() {
    let (p, unit, ctx, m) = full().await;
    let answering = p.answer_requests(&unit).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(2);
    })
    .await;
    let end = end(&m, 9, true);
    assert_eq!(dispatch().handle(&ctx, &end).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST, 77, 66]);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_cut_while_the_room_is_filled_admits_one_task_once() {
    let mut cuts = 0;
    for point in [
        POOL,
        "evt.coordinator.decision",
        "req.bridge.bind",
        "note.worker.impl.hgl-ai.77",
    ] {
        for after in 0.. {
            let (p, unit, ctx, m) = full().await;
            let answering = p.answer_requests(&unit).await;
            let end = end(&m, 9, true);
            p.hub.cut(point, after);
            let first = dispatch().handle(&ctx, &end).await;
            if first == Handled::Done {
                break;
            }
            cuts += 1;
            assert!(matches!(first, Handled::Stuck(_)), "{point} {after}");
            assert_eq!(dispatch().handle(&ctx, &end).await, Handled::Done);
            assert_eq!(assigned(&p), [FIRST, 77], "{point} {after}");
            assert!(answering.findings().is_empty());
        }
    }
    assert!(cuts >= 6, "{cuts}");
}

#[tokio::test]
async fn a_bridge_that_refuses_the_freed_room_leaves_it_to_the_next_task() {
    let (mut p, unit, ctx, m) = full().await;
    p.fixtures = p
        .fixtures
        .reply("req.bridge.bind.v1", Reply::refused("tree in use"));
    let answering = p.answer_requests(&unit).await;
    let first = end(&m, 9, true);
    assert_eq!(dispatch().handle(&ctx, &first).await, Handled::Done);
    // Both were tried and each refusal is on record.
    assert_eq!((assigned(&p), parked(&p)), (vec![FIRST], 4));
    // The bridge's reason is a text, so its parks state no word.
    assert_eq!(waits_for(&p)[2..], [Value::Null, Value::Null]);
    drop(answering);
    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", Reply::done());
    let _answering = p.answer_requests(&unit).await;
    let again = end(&m, 10, true);
    assert_eq!(dispatch().handle(&ctx, &again).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST, 77]);
}

#[tokio::test]
async fn the_owners_priority_goes_before_the_longest_wait() {
    let (p, unit, ctx, m) = full_with("demo").await;
    let answering = p.answer_requests(&unit).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["queue_priority"] = json!(["demo"]);
    })
    .await;
    let end = end(&m, 9, true);
    assert_eq!(dispatch().handle(&ctx, &end).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST, 66]);
    assert!(answering.findings().is_empty());
}

fn named(mut m: Message, names: &[&str]) -> Message {
    let own = m.body["names"].as_array_mut().unwrap();
    own.extend(names.iter().map(|n| json!(n)));
    m
}

/// A waiting task of hgl-ai gets these labels beside those of its class.
async fn relabel(p: &Player, m: &Message, seq: u64, issue: u64, names: &[&str]) -> Message {
    let mut m = named(m.clone(), names);
    m.place.seq = seq;
    m.env.id = format!("labelled-{issue}-{seq}");
    m.body["number"] = json!(issue);
    let key = format!("doc.state.task.hgl-ai.{issue}");
    revise(p, "state", &key, |r| {
        r["folded"] = json!({"place":seq,"id":m.env.id});
    })
    .await;
    m
}

/// Each pair of neighbours in the order of #4552. 77 is labelled before 66, and
/// the owner puts `demo` before hgl-ai.
#[tokio::test]
async fn priority_then_repository_then_bundle_then_place_orders_the_room() {
    type Waits = (&'static str, &'static [&'static str]);
    let cases: [(Waits, Waits, [u64; 2]); 7] = [
        // `priority` goes before the owner's order of repositories.
        (("demo", &[]), ("hgl-ai", &["priority"]), [66, 77]),
        (("demo", &["bundle"]), ("hgl-ai", &["priority"]), [66, 77]),
        // That order goes before `bundle`.
        (("hgl-ai", &["bundle"]), ("demo", &[]), [66, 77]),
        // In one repository.
        (("hgl-ai", &["bundle"]), ("hgl-ai", &["priority"]), [66, 77]),
        (("hgl-ai", &[]), ("hgl-ai", &["bundle"]), [66, 77]),
        // Alike in all else, so the first labelled.
        (("hgl-ai", &["bundle"]), ("hgl-ai", &["bundle"]), [77, 66]),
        (("demo", &["priority"]), ("demo", &["priority"]), [77, 66]),
    ];
    for (one, two, order) in cases {
        let (p, unit, ctx, m) = setup().await;
        roomy(&p, 1).await;
        let answering = p.answer_requests(&unit).await;
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        for (seq, issue, (repo, names)) in [(2, 77, one), (3, 66, two)] {
            let waits = named(label(&p, &m, seq, (repo, issue)).await, names);
            assert_eq!(dispatch().handle(&ctx, &waits).await, Handled::Done);
        }
        assert_eq!(assigned(&p), [FIRST]);
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["queue_priority"] = json!(["demo"]);
            r["tasks_in_hand"] = json!(2);
        })
        .await;
        let end = end(&m, 9, true);
        assert_eq!(dispatch().handle(&ctx, &end).await, Handled::Done);
        let want = [FIRST, order[0], order[1]];
        assert_eq!(assigned(&p), want, "{one:?} {two:?}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_label_that_changes_while_the_task_waits_moves_it() {
    // 77 waits longer. Once `bundle` is off again, 66 is behind it as before.
    let cases: [(&[&[&str]], u64); 3] = [
        (&[&["bundle"]], 66),
        (&[&["priority"]], 66),
        (&[&["bundle"], &[]], 77),
    ];
    for (changes, next) in cases {
        let (p, unit, ctx, m) = full().await;
        let answering = p.answer_requests(&unit).await;
        for (seq, names) in (4..).zip(changes) {
            let changed = relabel(&p, &m, seq, 66, names).await;
            assert_eq!(dispatch().handle(&ctx, &changed).await, Handled::Done);
        }
        assert_eq!(assigned(&p), [FIRST]);
        let end = end(&m, 9, true);
        assert_eq!(dispatch().handle(&ctx, &end).await, Handled::Done);
        assert_eq!(assigned(&p), [FIRST, next], "{changes:?}");
        assert!(answering.findings().is_empty());
    }
}

/// The open bind holds the only place, so the search would end before it.
#[tokio::test]
async fn an_open_step_is_finished_before_a_task_with_priority() {
    let (p, unit, ctx, m) = full().await;
    let answering = p.answer_requests(&unit).await;
    let end = end(&m, 9, true);
    // The end's own decision goes out, and that of the bind of 77 does not.
    p.hub.cut("evt.coordinator.decision", 1);
    let cut = dispatch().handle(&ctx, &end).await;
    assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
    let open = bind_requests(&p).pop().unwrap();
    assert_eq!(open.body["worker"]["issue"], 77);
    let urgent = relabel(&p, &m, 10, 66, &["priority"]).await;
    assert_eq!(dispatch().handle(&ctx, &urgent).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST]);
    assert_eq!(dispatch().handle(&ctx, &end).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST, 77]);
    assert!(answering.findings().is_empty());
}

/// State shows this one pull request of the repository as open, and its cap
/// is 1.
async fn one_pull(p: &Player, ctx: &Ctx, edit: impl FnOnce(&mut Value)) {
    for key in ctx.hub.doc_keys("doc.state.pr.").await.unwrap() {
        revise(p, "state", &key, |r| r["repo"] = json!("other")).await;
    }
    let mut pr = example("state/doc.state.pr.v1.examples/ok/with-task.json");
    edit(&mut pr);
    let state = p.connect("state");
    state.doc_create("doc.state.pr.only", pr).await.unwrap();
    revise(p, "rules", "doc.rules.rules", |r| {
        r["fleet"] = json!({"open_prs":{"hgl-ai":1}});
    })
    .await;
}

/// Nothing offers the room again once state has caught up with the landing.
#[tokio::test]
async fn the_landed_pull_that_state_still_shows_open_takes_no_place() {
    // At 12 it was opened again after the landing at 9.
    for (folded, given) in [(5, vec![FIRST, 77]), (12, vec![FIRST])] {
        let (p, unit, ctx, m) = full().await;
        let answering = p.answer_requests(&unit).await;
        one_pull(&p, &ctx, |pr| {
            pr["number"] = json!(365);
            pr["task"]["issue"] = json!(FIRST);
            pr["folded"]["place"] = json!(folded);
        })
        .await;
        let mut end = end(&m, 9, true);
        end.env.about.as_mut().unwrap().pr = Some(365);
        assert_eq!(dispatch().handle(&ctx, &end).await, Handled::Done);
        assert_eq!(assigned(&p), given, "{folded}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_landed_pull_linked_only_by_its_task_releases_the_place_once() {
    for (number, folded, given) in [
        (365, 5, vec![FIRST, 77]),
        (365, 12, vec![FIRST]),
        (366, 5, vec![FIRST]),
    ] {
        let (p, unit, ctx, m) = full().await;
        let answering = p.answer_requests(&unit).await;
        revise(&p, "state", "doc.state.task.ready", |task| {
            task["pr"] = json!({"number":365,"head":
                "0e9d8c7b6a5f4e3d2c1b0a99887766554433221f"});
            task["slot"] = json!({"seq":m.place.seq});
        })
        .await;
        one_pull(&p, &ctx, |pr| {
            pr.as_object_mut().unwrap().remove("task");
            pr["number"] = json!(number);
            pr["folded"]["place"] = json!(folded);
        })
        .await;
        let mut landing = end(&m, 9, true);
        landing.env.about.as_mut().unwrap().pr = Some(365);
        for _ in 0..2 {
            assert_eq!(dispatch().handle(&ctx, &landing).await, Handled::Done);
            assert_eq!(assigned(&p), given, "{number} {folded}");
        }
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_cut_offer_is_finished_past_a_task_that_its_repository_holds_back() {
    let mut cuts = 0;
    for point in [
        POOL,
        "evt.coordinator.decision",
        "req.bridge.bind",
        "note.worker.impl.demo.66",
    ] {
        for after in 0.. {
            let (p, unit, ctx, m) = full_with("demo").await;
            let answering = p.answer_requests(&unit).await;
            // The first that waits, 77, has no room in its repository.
            one_pull(&p, &ctx, |pr| {
                pr["number"] = json!(7);
                pr.as_object_mut().unwrap().remove("task");
            })
            .await;
            let end = end(&m, 9, true);
            p.hub.cut(point, after);
            let first = dispatch().handle(&ctx, &end).await;
            if first == Handled::Done {
                break;
            }
            cuts += 1;
            assert_eq!(dispatch().handle(&ctx, &end).await, Handled::Done);
            assert_eq!(assigned(&p), [FIRST, 66], "{point} {after}");
            assert!(answering.findings().is_empty());
        }
    }
    assert!(cuts >= 6, "{cuts}");
}

/// The same event does not offer the task the room again.
#[tokio::test]
async fn a_cut_before_a_refusal_is_on_record_asks_for_no_second_bind() {
    let (mut p, unit, ctx, m) = full().await;
    p.fixtures = p
        .fixtures
        .reply("req.bridge.bind.v1", Reply::refused("tree in use"));
    let answering = p.answer_requests(&unit).await;
    let first = end(&m, 9, true);
    // The end's own decision goes out, and the first park does not.
    p.hub.cut("evt.coordinator.decision", 1);
    let cut = dispatch().handle(&ctx, &first).await;
    assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
    for _ in 0..2 {
        assert_eq!(dispatch().handle(&ctx, &first).await, Handled::Done);
    }
    let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    let refused = sent.filter(|m| m.body["reason"] == "bind refused: tree in use");
    let refused: Vec<_> = refused.map(|m| m.env.about.unwrap().issue).collect();
    assert_eq!(refused, [Some(77), Some(66)]);
    let mut binds = p.hub.sent_calls();
    binds.retain(|(subject, _)| subject.starts_with("req.bridge.bind"));
    // The first task's, and one for each of the two.
    assert_eq!(binds.len(), 3, "{binds:?}");
    drop(answering);

    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", Reply::done());
    let _answering = p.answer_requests(&unit).await;
    let next = end(&m, 10, true);
    assert_eq!(dispatch().handle(&ctx, &next).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST, 77]);
}

/// The first of two tasks gets a worker whose bridge is silent (#4239).
#[tokio::test]
async fn a_silent_bridge_holds_back_only_the_task_that_it_was_asked_for() {
    use hgl_ai_kit::Level;
    let (mut p, unit, ctx, m) = full().await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(3);
    })
    .await;
    let binds = || {
        let mut all = bind_requests(&p);
        all.retain(|b| b.body["worker"]["issue"] == 77);
        all
    };
    let first = end(&m, 9, true);
    assert_eq!(
        with_silence(dispatch(), &p, &ctx, &first, "host-a").await,
        Handled::Done
    );
    assert_eq!(assigned(&p), [FIRST, 66]);
    let (level, detail) = open_binds(&ctx).await;
    assert_eq!(level, Level::Warn);
    let why = "hgl-ai#77: the bridge of host-a did not answer the bind of impl";
    assert!(detail.contains(why), "{detail}");

    // Later room asks no second time before the bind is due.
    let next = end(&m, 10, true);
    assert_eq!(
        with_silence(dispatch(), &p, &ctx, &next, "host-a").await,
        Handled::Done
    );
    assert_eq!(binds().len(), 1);

    // Still silent when it is due, and then back.
    p.clock.advance(chrono::Duration::seconds(300));
    let due = binds_due(&p, &ctx, 1).await.remove(0);
    assert_eq!(
        with_silence(dispatch(), &p, &ctx, &due, "host-a").await,
        Handled::Done
    );
    assert_eq!((binds().len(), assigned(&p).len()), (2, 2));
    assert_eq!(open_binds(&ctx).await.0, Level::Warn);
    p.clock.advance(chrono::Duration::seconds(300));
    let due = binds_due(&p, &ctx, 2).await.remove(1);
    let answering = p.answer_requests(&unit).await;
    for _ in 0..2 {
        assert_eq!(dispatch().handle(&ctx, &due).await, Handled::Done);
        assert_eq!(assigned(&p), [FIRST, 66, 77]);
    }
    let asked = binds();
    assert_eq!(asked.len(), 3);
    assert!(asked.iter().all(|b| b.body == asked[0].body));
    assert_eq!(open_binds(&ctx).await.0, Level::Ok);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// A new label's own bind has no answer. The next label is served.
#[tokio::test]
async fn a_label_whose_bind_has_no_answer_is_done_and_the_next_task_starts() {
    let (p, _, ctx, m) = setup().await;
    roomy(&p, 2).await;
    let other = label(&p, &m, 2, ("hgl-ai", 77)).await;
    for m in [&m, &other] {
        assert_eq!(
            with_silence(dispatch(), &p, &ctx, m, "host-a").await,
            Handled::Done
        );
    }
    assert_eq!(assigned(&p), [77]);
}

/// The event is delivered again after the wake for its bind went out.
#[tokio::test]
async fn an_event_that_comes_again_leaves_its_bind_a_wake_for_the_next_try() {
    let (p, unit, ctx, m) = setup().await;
    let outcome = with_silence(dispatch(), &p, &ctx, &m, "host-a").await;
    assert_eq!(outcome, Handled::Done);
    p.clock.advance(chrono::Duration::seconds(300));
    let early = binds_due(&p, &ctx, 1).await.remove(0);
    // The second delivery asks before that wake is read, which then asks nothing.
    for m in [&m, &early] {
        let outcome = with_silence(dispatch(), &p, &ctx, m, "host-a").await;
        assert_eq!(outcome, Handled::Done);
        assert_eq!(bind_requests(&p).len(), 2);
    }
    p.clock.advance(chrono::Duration::seconds(300));
    let due = binds_due(&p, &ctx, 2).await.remove(1);
    assert_eq!(due.body["trigger"], early.body["trigger"]);
    let answering = p.answer_requests(&unit).await;
    assert_eq!(dispatch().handle(&ctx, &due).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST]);
    assert_eq!(open_binds(&ctx).await.0, hgl_ai_kit::Level::Ok);
    assert!(answering.findings().is_empty());
}

/// Every account that can take the two tasks is on the silent host.
#[tokio::test]
async fn a_silent_host_takes_one_place_and_the_rest_wait_until_it_answers() {
    let (mut p, unit, ctx, m) = full().await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(3);
        for row in r["mix"].as_array_mut().unwrap() {
            if row["role"] == "impl" {
                row["models"].as_array_mut().unwrap().truncate(1);
            }
        }
    })
    .await;
    let before = bind_requests(&p).len();
    let first = end(&m, 9, true);
    let outcome = with_silence(dispatch(), &p, &ctx, &first, "host-a").await;
    assert_eq!(outcome, Handled::Done);
    let asked = bind_requests(&p);
    assert_eq!(asked.len(), before + 1);
    assert_eq!(asked[before].body["worker"]["issue"], 77);
    let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    let mut parks = sent.filter(|m| m.body["action"] == "park");
    let park = parks.next_back().unwrap();
    assert_eq!(park.env.about.unwrap().issue, Some(66));
    assert_eq!(park.body["for"], "hold");
    let why = park.body["reason"].as_str().unwrap();
    assert!(
        why.contains("the bridge of host-a does not answer"),
        "{why}"
    );

    p.clock.advance(chrono::Duration::seconds(300));
    let due = binds_due(&p, &ctx, 1).await.remove(0);
    let answering = p.answer_requests(&unit).await;
    assert_eq!(dispatch().handle(&ctx, &due).await, Handled::Done);
    assert_eq!(assigned(&p), [FIRST, 77, 66]);
    assert_eq!(open_binds(&ctx).await.0, hgl_ai_kit::Level::Ok);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// Only the reply was lost: the bridge wrote the bind and says so.
#[tokio::test]
async fn a_bind_that_the_bridge_states_late_is_finished_by_its_event() {
    let (p, unit, ctx, m) = setup().await;
    let outcome = with_silence(dispatch(), &p, &ctx, &m, "host-a").await;
    assert_eq!(outcome, Handled::Done);
    let mut binding = bind_requests(&p)[0].body.clone();
    let worker = binding.as_object_mut().unwrap().remove("worker").unwrap();
    let doc = json!({"seat":worker,"repo":"hgl-ai","issue":FIRST,"bindings":[binding]});
    let bridge = p.connect("bridge.host-a");
    bridge.doc_create(IMPL_DOC, doc).await.unwrap();
    let mut bound = example("bridge/evt.bridge.seat.v1.examples/ok/bound.json");
    bound["body"]["seat"] = worker;
    bound["body"]["task"] = json!({"repo":"hgl-ai","issue":FIRST});
    let bound = Message::decode(&serde_json::to_vec(&bound).unwrap(), Place::new("EVT", 9));
    let bound = bound.unwrap();
    let answering = p.answer_requests(&unit).await;
    for _ in 0..2 {
        assert_eq!(dispatch().handle(&ctx, &bound).await, Handled::Done);
        assert_eq!(assigned(&p), [FIRST]);
    }
    assert_eq!(open_binds(&ctx).await.0, hgl_ai_kit::Level::Ok);
    assert!(answering.findings().is_empty());
}

/// The worker's document as its bridge wrote it, with this put in.
pub(super) async fn seat_doc(p: &Player, issue: u64, bindings: Value, with: Value) -> String {
    let key = format!("doc.bridge.seat.worker.impl.hgl-ai.{issue}");
    let mut doc = json!({"seat":{"kind":"worker","role":"impl","repo":"hgl-ai","issue":issue},
        "repo":"hgl-ai","issue":issue,"bindings":bindings});
    for (name, value) in with.as_object().unwrap() {
        doc[name] = value.clone();
    }
    let bridge = p.connect("bridge.host-a");
    bridge.doc_create(&key, doc).await.unwrap();
    key
}

/// The bad document's place still counts, and other tasks go on (#4394).
#[tokio::test]
async fn a_seat_document_that_cannot_be_read_stops_no_other_task() {
    for bad in [
        json!({"voided":[1]}),
        json!({"turns":"none"}),
        json!({"bindings":"none"}),
        json!({"seat":"none"}),
    ] {
        let (mut p, unit, ctx, _) = full().await;
        let mut binding = bind_requests(&p)[0].body.clone();
        binding.as_object_mut().unwrap().remove("worker");
        let key = seat_doc(&p, FIRST, json!([binding]), bad.clone()).await;
        let before = ctx.hub.doc_get(&key).await.unwrap().unwrap();
        let answering = p.answer_requests(&unit).await;
        let e = example("rules/evt.rules.changed.v1.examples/ok/set.json");
        let e = serde_json::to_vec(&e).unwrap();
        for (seq, n, want) in [
            (10, 1, vec![FIRST]),
            (11, 2, vec![FIRST, 77]),
            (12, 3, vec![FIRST, 77, 66]),
        ] {
            revise(&p, "rules", "doc.rules.rules", |r| {
                r["tasks_in_hand"] = json!(n);
            })
            .await;
            let mut changed = Message::decode(&e, Place::new("EVT", seq)).unwrap();
            changed.env.id = format!("rules-{seq}");
            assert_eq!(dispatch().handle(&ctx, &changed).await, Handled::Done);
            assert_eq!(assigned(&p), want, "{bad}");
        }
        assert_eq!(ctx.hub.doc_get(&key).await.unwrap(), Some(before));
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// Its own event is done too, or it would hold back all that follow it.
#[tokio::test]
async fn a_task_with_a_bad_seat_document_starts_once_it_can_be_read() {
    let (mut p, unit, ctx, m) = setup().await;
    roomy(&p, 3).await;
    let answering = p.answer_requests(&unit).await;
    let key = seat_doc(&p, 77, json!([]), json!({"voided":"none"})).await;
    let held = label(&p, &m, 2, ("hgl-ai", 77)).await;
    let other = label(&p, &m, 3, ("hgl-ai", 66)).await;
    for m in [&m, &held, &other] {
        assert_eq!(dispatch().handle(&ctx, m).await, Handled::Done);
    }
    assert_eq!(assigned(&p), [FIRST, 66]);
    let (level, detail) = open_binds(&ctx).await;
    assert_eq!(level, hgl_ai_kit::Level::Warn);
    let why = format!("hgl-ai#77: {key} cannot be read");
    assert!(detail.contains(&why), "{detail}");
    let since = detail.split(": ").next().unwrap().to_owned();

    // A try that finds it as bad keeps the entry, with the time of the first.
    p.clock.advance(chrono::Duration::seconds(300));
    let due = binds_due(&p, &ctx, 1).await.remove(0);
    assert_eq!(dispatch().handle(&ctx, &due).await, Handled::Done);
    let (level, detail) = open_binds(&ctx).await;
    assert_eq!(level, hgl_ai_kit::Level::Warn);
    assert!(detail.starts_with(&since), "{detail}, not {since}");
    assert_eq!(assigned(&p), [FIRST, 66]);

    revise(&p, "bridge.host-a", &key, |doc| doc["voided"] = json!([])).await;
    p.clock.advance(chrono::Duration::seconds(300));
    let due = binds_due(&p, &ctx, 2).await.remove(1);
    for _ in 0..2 {
        assert_eq!(dispatch().handle(&ctx, &due).await, Handled::Done);
        assert_eq!(assigned(&p), [FIRST, 66, 77]);
    }
    assert_eq!(open_binds(&ctx).await.0, hgl_ai_kit::Level::Ok);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// A control seat's document is of no task, so nothing waits that names it.
#[tokio::test]
async fn the_health_check_names_a_bad_document_of_no_task() {
    use hgl_ai_kit::Level;
    let (p, _, ctx, _) = setup().await;
    let check = async || {
        let checks = dispatch().checks(&ctx).await;
        let check = checks.into_iter().find(|c| c.name == "seat-documents");
        let check = check.unwrap();
        (check.level, check.detail)
    };
    assert_eq!(check().await.0, Level::Ok);
    let key = "doc.bridge.seat.control.architect";
    let bridge = p.connect("bridge.host-a");
    let doc = json!({"seat":{"kind":"control","name":"architect"},"turns":"none"});
    bridge.doc_create(key, doc).await.unwrap();
    let (level, detail) = check().await;
    assert_eq!(level, Level::Warn);
    assert!(detail.contains(key), "{detail}");
}

/// An escalation goes to the one controller. With none or two it reaches nobody.
#[tokio::test]
async fn the_health_check_fails_without_exactly_one_controller_seat() {
    use hgl_ai_kit::Level;
    let (p, _, ctx, _) = setup().await;
    let seat = |name: &str| json!({"name":name,"role":"controller","account":"claude-a","model":"claude-opus-5-5"});
    for (seats, want) in [
        (vec![], Level::Fail),
        (vec![seat("controller")], Level::Ok),
        (vec![seat("controller"), seat("second")], Level::Fail),
    ] {
        revise(&p, "rules", "doc.rules.rules", |r| r["seat"] = json!(seats)).await;
        let checks = dispatch().checks(&ctx).await;
        let check = checks.iter().find(|c| c.name == "controller-seat").unwrap();
        assert_eq!(check.level, want, "{}", check.detail);
    }
}

/// A seat's document that keeps a refused end, which only v3 can.
#[tokio::test]
async fn a_seat_document_with_a_refused_end_is_read() {
    let (p, _, ctx, _) = setup().await;
    let doc = example("bridge/doc.bridge.seat.v3.examples/ok/end-refused.json");
    let worker: Worker = serde_json::from_value(doc["seat"].clone()).unwrap();
    let mut seen = hgl_ai_coordinator::Snapshot::default();
    seen.seat(doc.clone()).unwrap();
    let current = seen.workers[&worker].current.as_ref().unwrap();
    assert_eq!((current.number, current.host.as_str()), (2, "host-b"));

    let key = format!("doc.bridge.seat.{}", worker.seat().key().unwrap());
    let bridge = p.connect("bridge.host-b");
    bridge.doc_create(&key, doc).await.unwrap();
    let checks = dispatch().checks(&ctx).await;
    let check = checks.iter().find(|c| c.name == "seat-documents").unwrap();
    assert_eq!(check.level, hgl_ai_kit::Level::Ok, "{}", check.detail);
}

use hgl_ai_coordinator::expected::Monitor;

pub(super) fn work_events(p: &Player, kind: &str) -> Vec<Message> {
    p.hub
        .stored()
        .into_iter()
        .map(|s| s.decode().unwrap())
        .filter(|m| {
            m.env.kind == kind
                && (kind == "evt.coordinator.alert" || m.body["rule"] == "recheck-queue")
        })
        .collect()
}

pub(super) async fn check_queue(monitor: &mut Monitor, ctx: &Ctx) {
    monitor
        .check(ctx.hub.as_ref(), &Default::default(), Default::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn resuming_offers_each_eligible_task_once_and_keeps_owner_questions() {
    let (mut p, unit, ctx, m) = setup().await;
    roomy(&p, 0).await;
    let answering = p.answer_requests(&unit).await;
    super::question::ask(&p, "q-0123abcd", Some("hgl-ai#99")).await;
    for (place, issue) in [(1, 66), (2, 77), (3, 88), (4, 99)] {
        let next = label(&p, &m, place, ("hgl-ai", issue)).await;
        assert_eq!(dispatch().handle(&ctx, &next).await, Handled::Done);
    }
    assert_eq!(waits_for(&p), ["hold", "hold", "hold", "owner"]);
    let parks = p
        .hub
        .stored()
        .into_iter()
        .map(|s| s.decode().unwrap())
        .filter(|m| m.body["paused"] == true)
        .count();
    assert_eq!(parks, 3);
    let mut monitor = Monitor::default();
    check_queue(&mut monitor, &ctx).await;
    check_queue(&mut monitor, &ctx).await;
    let alerts = work_events(&p, "evt.coordinator.alert");
    assert_eq!(alerts.len(), 2);
    assert!(alerts.iter().any(|m| m.body["cause"] == "pause"));
    assert!(alerts.iter().any(|m| m.body["cause"] == "owner_question"));
    assert!(assigned(&p).is_empty());
    // No rules event or scheduler tick. Lose ready between the wake and delivery.
    roomy(&p, 4).await;
    check_queue(&mut monitor, &ctx).await;
    revise(&p, "state", "doc.state.task.hgl-ai.88", |row| {
        row.as_object_mut().unwrap().remove("queue");
    })
    .await;
    let wakes = work_events(&p, "evt.coordinator.decision");
    assert_eq!(wakes.len(), 1);
    for _ in 0..2 {
        assert_eq!(dispatch().handle(&ctx, &wakes[0]).await, Handled::Done);
    }
    p.clock.advance(chrono::Duration::days(10));
    check_queue(&mut Monitor::default(), &ctx).await;
    for wake in work_events(&p, "evt.coordinator.decision") {
        assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    }
    assert_eq!(assigned(&p), [66, 77]);
    assert_eq!(bind_requests(&p).len(), 2);
    let alerts = work_events(&p, "evt.coordinator.alert");
    assert_eq!(alerts.len(), 3);
    assert_eq!(alerts[2].body["cause"], "pause");
    assert_eq!(alerts[2].body["state"], "recovered");
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

async fn current_rules_change(ctx: &Ctx, seq: u64) -> Message {
    let doc = ctx.hub.doc_get("doc.rules.rules").await.unwrap().unwrap();
    let mut rules = super::start_labels::rules_changed(seq);
    rules.body["revision"] = json!(doc.revision.0);
    rules
}

#[tokio::test]
async fn replaying_a_resume_preserves_its_park_even_when_room_opens() {
    replay_resume(false).await;
}

#[tokio::test]
async fn replaying_a_rules_change_preserves_its_park_even_when_room_opens() {
    replay_resume(true).await;
}

async fn replay_resume(by_rules: bool) {
    let (mut p, unit, ctx, m) = setup().await;
    roomy(&p, 0).await;
    let answering = p.answer_requests(&unit).await;
    for (place, issue) in [(1, 66), (2, 77)] {
        let next = label(&p, &m, place, ("hgl-ai", issue)).await;
        assert_eq!(dispatch().handle(&ctx, &next).await, Handled::Done);
    }
    let mut monitor = Monitor::default();
    check_queue(&mut monitor, &ctx).await;
    roomy(&p, 1).await;
    let wake = if by_rules {
        let mut rules = current_rules_change(&ctx, 3).await;
        inject(&p, &mut rules);
        rules
    } else {
        check_queue(&mut monitor, &ctx).await;
        work_events(&p, "evt.coordinator.decision").remove(0)
    };
    // The decision is published but its note is still due on this delivery.
    let mut interrupted = dispatch();
    interrupted.notes = Arc::new(CutDelivery);
    let cut = interrupted.handle(&ctx, &wake).await;
    assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
    assert!(assigned(&p).is_empty());
    assert_eq!(bind_requests(&p).len(), 1);
    assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    assert_eq!(assigned(&p), [66]);
    assert_eq!(waits_for(&p), ["hold", "hold", "room"]);

    // Lose the acknowledgement. The old wake has already decided both tasks.
    roomy(&p, 2).await;
    assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    assert_eq!(assigned(&p), [66]);
    assert_eq!(bind_requests(&p).len(), 1);
    assert_eq!(parked(&p), 3);

    check_queue(&mut Monitor::default(), &ctx).await;
    let mut wakes = work_events(&p, "evt.coordinator.decision");
    assert_eq!(wakes.len(), if by_rules { 1 } else { 2 });
    let next = wakes.pop().unwrap();
    assert_eq!(dispatch().handle(&ctx, &next).await, Handled::Done);
    assert_eq!(assigned(&p), [66, 77]);
    assert_eq!(bind_requests(&p).len(), 2);
    assert!(answering.findings().is_empty());
    assert!(p.check_published(&unit).is_empty());
}

#[tokio::test]
async fn restart_and_progress_checks_do_not_repeat_an_unknown_bind() {
    let (p, unit, ctx, m) = full().await;
    roomy(&p, 3).await;
    // A separate waiting task makes recovery run even with an unanswered bind.
    assert_eq!(
        with_silence(dispatch(), &p, &ctx, &end(&m, 9, true), "host-a").await,
        Handled::Done
    );
    let before = bind_requests(&p).len();
    assert_eq!(assigned(&p), [FIRST, 66]);
    // Answer any unexpected request so the assertion reports the extra bind.
    let answering = p.answer_requests(&unit).await;
    roomy(&p, 1).await;
    let waiting = label(&p, &m, 12, ("hgl-ai", 88)).await;
    assert_eq!(dispatch().handle(&ctx, &waiting).await, Handled::Done);
    for _ in 0..2 {
        p.clock.advance(chrono::Duration::seconds(600));
        check_queue(&mut Monitor::default(), &ctx).await;
        for wake in work_events(&p, "evt.coordinator.decision") {
            assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
        }
    }
    assert_eq!(bind_requests(&p).len(), before);
    assert!(answering.findings().is_empty());
    assert!(!work_events(&p, "evt.coordinator.decision").is_empty());
    assert_eq!(assigned(&p), [FIRST, 66]);
}

#[tokio::test]
async fn one_capacity_alert_for_the_full_fleet_until_progress_reopens_it() {
    let (mut p, unit, ctx, _) = full().await;
    let answering = p.answer_requests(&unit).await;
    let mut monitor = Monitor::default();
    for _ in 0..2 {
        check_queue(&mut monitor, &ctx).await;
    }
    let alerts = work_events(&p, "evt.coordinator.alert");
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].body["cause"], "capacity");
    assert!(alerts[0].body.get("repo").is_none());
    let wakes = work_events(&p, "evt.coordinator.decision");
    assert_eq!(wakes.len(), 1);
    assert_eq!(dispatch().handle(&ctx, &wakes[0]).await, Handled::Done);
    roomy(&p, 3).await;
    revise(&p, "rules", "doc.rules.rules", |rules| {
        rules["expected_work"] = json!({"progress_seconds":7})
    })
    .await;
    p.clock.advance(chrono::Duration::seconds(7));
    check_queue(&mut monitor, &ctx).await;
    let wakes = work_events(&p, "evt.coordinator.decision");
    assert_eq!(wakes.len(), 2);
    for _ in 0..2 {
        assert_eq!(dispatch().handle(&ctx, &wakes[1]).await, Handled::Done);
    }
    check_queue(&mut monitor, &ctx).await;
    assert_eq!(assigned(&p), [FIRST, 77, 66]);
    let alerts = work_events(&p, "evt.coordinator.alert");
    assert_eq!(alerts.len(), 2);
    assert_eq!(alerts[1].body["state"], "recovered");
    assert_eq!(alerts[1].body["opening"], alerts[0].env.id);
    assert!(answering.findings().is_empty());
    assert!(p.check_published(&unit).is_empty());
}

#[tokio::test]
async fn recheck_restores_a_cut_state_wait_before_deferring_to_it() {
    let (p, unit, ctx, m) = setup().await;
    roomy(&p, 0).await;
    let answering = p.answer_requests(&unit).await;
    let other = label(&p, &m, 2, ("hgl-ai", 77)).await;
    for event in [&m, &other] {
        assert_eq!(dispatch().handle(&ctx, event).await, Handled::Done);
    }
    let doc = super::late_state::unwritten(&p, &m).await;
    roomy(&p, 2).await;
    check_queue(&mut Monitor::default(), &ctx).await;
    let wake = work_events(&p, "evt.coordinator.decision").remove(0);
    p.hub.cut("doc.coordinator.waits", 0);
    let cut = dispatch().handle(&ctx, &wake).await;
    assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
    super::late_state::written(&p, doc).await;
    for _ in 0..2 {
        assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    }
    assert_eq!(assigned(&p), [77]);
    let caught = super::late_state::woken(&p, &ctx).await;
    assert_eq!(dispatch().handle(&ctx, &caught).await, Handled::Done);
    assert_eq!(assigned(&p), [77, FIRST]);
    assert!(answering.findings().is_empty());
}

pub(crate) fn refused_offers(p: &Player) -> Vec<u64> {
    p.hub
        .stored()
        .into_iter()
        .map(|s| s.decode().unwrap())
        .filter(|m| m.body["rule"] == "queue-bind-refused")
        .map(|m| {
            assert_eq!(m.body["state"], "not-acted");
            assert_eq!(m.body["action"], "park");
            m.body["trigger"].as_u64().unwrap()
        })
        .collect()
}

#[tokio::test]
async fn replay_a_refused_relabel_after_a_cut_before_publication() {
    let (mut p, unit, ctx, m) = setup().await;
    roomy(&p, 0).await;
    let first = label(&p, &m, 2, ("hgl-ai", 77)).await;
    assert_eq!(dispatch().handle(&ctx, &first).await, Handled::Done);
    assert_eq!(waits_for(&p), ["hold"]);
    roomy(&p, 1).await;
    let again = relabel(&p, &m, 3, 77, &["priority"]).await;
    p.fixtures = p
        .fixtures
        .reply("req.bridge.bind.v1", Reply::refused("tree in use"));
    let answering = p.answer_requests(&unit).await;
    p.hub.cut("evt.coordinator.decision", 0);
    let cut = dispatch().handle(&ctx, &again).await;
    assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
    assert!(refused_offers(&p).is_empty());
    for _ in 0..2 {
        assert_eq!(dispatch().handle(&ctx, &again).await, Handled::Done);
        assert_eq!(refused_offers(&p), [3]);
        assert_eq!(bind_requests(&p).len(), 1);
    }
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn recheck_and_rules_share_one_resume_even_on_a_refused_bind() {
    for watch_first in [true, false] {
        let (mut p, unit, ctx, m) = setup().await;
        roomy(&p, 0).await;
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        let mut monitor = Monitor::default();
        check_queue(&mut monitor, &ctx).await;
        roomy(&p, 1).await;
        let mut rules = current_rules_change(&ctx, 2).await;
        if !watch_first {
            inject(&p, &mut rules);
        }
        check_queue(&mut monitor, &ctx).await;
        let wake = work_events(&p, "evt.coordinator.decision").remove(0);
        if watch_first {
            inject(&p, &mut rules);
        }
        let pair = if watch_first {
            [&wake, &rules]
        } else {
            [&rules, &wake]
        };
        p.fixtures = p
            .fixtures
            .reply("req.bridge.bind.v1", Reply::refused("tree in use"));
        let answering = p.answer_requests(&unit).await;
        for event in pair.into_iter().cycle().take(4) {
            assert_eq!(dispatch().handle(&ctx, event).await, Handled::Done);
            assert_eq!(bind_requests(&p).len(), 1, "watch first {watch_first}");
        }
        p.clock.advance(chrono::Duration::seconds(301));
        check_queue(&mut monitor, &ctx).await;
        assert!(
            work_events(&p, "evt.coordinator.alert")
                .iter()
                .any(|m| m.body["cause"] == "progress" && m.body["state"] == "open")
        );
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["tasks_in_hand"] = json!(2);
        })
        .await;
        let next = work_events(&p, "evt.coordinator.decision").remove(1);
        assert_eq!(dispatch().handle(&ctx, &next).await, Handled::Done);
        assert_eq!(bind_requests(&p).len(), 2);
        assert_eq!(refused_offers(&p), [pair[0].place.seq, next.place.seq]);
        roomy(&p, 0).await;
        check_queue(&mut monitor, &ctx).await;
        let pause = work_events(&p, "evt.coordinator.decision").remove(2);
        assert_eq!(dispatch().handle(&ctx, &pause).await, Handled::Done);
        assert_eq!(waits_for(&p).iter().filter(|w| *w == "hold").count(), 2);
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn recheck_registers_a_new_question_on_the_only_paused_task() {
    enum Resume {
        BeforeCheck,
        BeforeAnswer,
        AfterAnswer,
    }
    for resume in [
        Resume::BeforeCheck,
        Resume::BeforeAnswer,
        Resume::AfterAnswer,
    ] {
        let (p, unit, ctx, m) = setup().await;
        roomy(&p, 0).await;
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        let mut monitor = Monitor::default();
        check_queue(&mut monitor, &ctx).await;
        let q = "q-0123abcd";
        super::question::ask(&p, q, Some("hgl-ai#2385")).await;
        if matches!(resume, Resume::BeforeCheck) {
            roomy(&p, 1).await;
            check_queue(&mut monitor, &ctx).await;
        } else {
            for _ in 0..5 {
                p.clock.advance(chrono::Duration::seconds(60));
                check_queue(&mut monitor, &ctx).await;
            }
        }
        let wake = work_events(&p, "evt.coordinator.decision").remove(0);
        let answering = p.answer_requests(&unit).await;
        assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
        assert!(bind_requests(&p).is_empty());
        assert_eq!(waits_for(&p), ["hold", "owner"]);
        if matches!(resume, Resume::BeforeAnswer) {
            roomy(&p, 1).await;
        }
        super::question::answer(&p, q, "answered").await;
        let over = super::question::over(&p, &ctx, 1).await;
        assert_eq!(dispatch().handle(&ctx, &over).await, Handled::Done);
        if matches!(resume, Resume::AfterAnswer) {
            assert_eq!(waits_for(&p), ["hold", "owner", "hold"]);
            // Lose the ack for the answer. Only a fresh wake may use the new place.
            roomy(&p, 1).await;
            assert_eq!(dispatch().handle(&ctx, &over).await, Handled::Done);
            assert!(bind_requests(&p).is_empty());
            assert_eq!(waits_for(&p), ["hold", "owner", "hold"]);
            check_queue(&mut monitor, &ctx).await;
            let next = work_events(&p, "evt.coordinator.decision").remove(1);
            assert_eq!(dispatch().handle(&ctx, &next).await, Handled::Done);
        }
        assert_eq!(assigned(&p), [FIRST]);
        assert_eq!(bind_requests(&p).len(), 1);
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn recheck_replaces_a_legacy_owner_park_during_pause() {
    let (p, _, ctx, m) = setup().await;
    roomy(&p, 0).await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    row::edit(&p, |row| row["parked"] = json!("owner")).await;
    check_queue(&mut Monitor::default(), &ctx).await;
    let wake = work_events(&p, "evt.coordinator.decision").remove(0);
    assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    check_queue(&mut Monitor::default(), &ctx).await;
    assert_eq!(work_events(&p, "evt.coordinator.decision").len(), 1);
    assert_eq!(waits_for(&p), ["hold", "hold"]);
    assert!(bind_requests(&p).is_empty());
}

#[tokio::test]
async fn recheck_retires_capacity_when_start_labels_exclude_the_waiters() {
    let (p, _, ctx, _) = full().await;
    check_queue(&mut Monitor::default(), &ctx).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["start_labels"] = json!({"hgl-ai":["unit:none"]})
    })
    .await;
    check_queue(&mut Monitor::default(), &ctx).await;
    assert_eq!(work_events(&p, "evt.coordinator.decision").len(), 1);
    let alerts = work_events(&p, "evt.coordinator.alert");
    assert_eq!(alerts[1].body["state"], "recovered");
}

#[tokio::test]
async fn recheck_validates_a_preexisting_wake() {
    let (_p, _, ctx, _) = full().await;
    let rules = ctx.hub.doc_get("doc.rules.rules").await.unwrap().unwrap();
    let pool = row::pool(&ctx).await;
    let slot = ctx.hub.clock().now().timestamp() / 300;
    let id = format!("queue-{}-{}-{slot}", rules.revision.0, pool.revision.0);
    ctx.hub
        .publish(Draft::new("evt.coordinator.decision", json!({})).id(id))
        .await
        .unwrap();
    assert!(
        Monitor::default()
            .check(ctx.hub.as_ref(), &Default::default(), Default::default())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn recheck_ignores_a_followed_repository() {
    let (p, _, ctx, _) = full().await;
    let landing =
        toml::from_str("[github.gate.hgl-ai]\nfollowed = true\n[landing]\noverriders = []")
            .unwrap();
    check_queue(&mut Monitor::new(&landing), &ctx).await;
    assert!(work_events(&p, "evt.coordinator.alert").is_empty());
    assert!(work_events(&p, "evt.coordinator.decision").is_empty());
}

#[tokio::test]
async fn recheck_coalesces_wakes_queued_across_a_pause_until_progress() {
    let (mut p, unit, ctx, _) = full().await;
    let mut monitor = Monitor::default();
    roomy(&p, 0).await;
    check_queue(&mut monitor, &ctx).await;
    p.clock.advance(chrono::Duration::seconds(301));
    roomy(&p, 3).await;
    check_queue(&mut monitor, &ctx).await;
    let wakes = work_events(&p, "evt.coordinator.decision");
    assert_eq!(wakes.len(), 2);
    p.fixtures = p
        .fixtures
        .reply("req.bridge.bind.v1", Reply::refused("tree in use"));
    let answering = p.answer_requests(&unit).await;
    let before = bind_requests(&p).len();
    for wake in wakes {
        assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
        assert_eq!(bind_requests(&p).len(), before + 2);
    }
    p.clock.advance(chrono::Duration::seconds(300));
    check_queue(&mut monitor, &ctx).await;
    let next = work_events(&p, "evt.coordinator.decision").remove(2);
    assert_eq!(dispatch().handle(&ctx, &next).await, Handled::Done);
    assert_eq!(bind_requests(&p).len(), before + 4);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn recheck_retires_capacity_when_the_bridge_refuses_a_free_place() {
    let (mut p, unit, ctx, _) = full().await;
    check_queue(&mut Monitor::default(), &ctx).await;
    roomy(&p, 3).await;
    p.fixtures = p
        .fixtures
        .reply("req.bridge.bind.v1", Reply::refused("tree in use"));
    let answering = p.answer_requests(&unit).await;
    let wake = work_events(&p, "evt.coordinator.decision").remove(0);
    assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    check_queue(&mut Monitor::default(), &ctx).await;
    let alerts = work_events(&p, "evt.coordinator.alert");
    assert_eq!(alerts[0].body["cause"], "capacity");
    assert!(
        alerts
            .iter()
            .any(|a| a.body["opening"] == alerts[0].env.id && a.body["state"] == "recovered")
    );
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_effort_offer_fits_the_bridge_and_a_refusal_tries_the_next_effort() {
    effort_fallback(LoginHistory::None).await;
}

#[tokio::test]
async fn a_legacy_refusal_still_tries_the_next_effort_for_an_unchanged_login() {
    effort_fallback(LoginHistory::SameStream).await;
}

#[tokio::test]
async fn a_legacy_refusal_can_reference_a_login_change_in_an_earlier_evt() {
    effort_fallback(LoginHistory::EarlierStream).await;
}

enum LoginHistory {
    None,
    SameStream,
    EarlierStream,
}

async fn effort_fallback(history: LoginHistory) {
    let (mut p, unit, ctx, mut m) = setup().await;
    let legacy = !matches!(history, LoginHistory::None);
    if legacy {
        inject(&p, &mut read_login(1, "host-a", "claude-a", true));
        ctx.hub
            .doc_create(
                "doc.coordinator.allowances",
                json!({"waits":[],"logins":[
                    {"host":"host-a","login":"claude-a","signed_in":true,"at":1}
                ]}),
            )
            .await
            .unwrap();
        if matches!(history, LoginHistory::EarlierStream) {
            p.clock.advance(chrono::Duration::seconds(1));
            p.hub.remake_stream("EVT");
            super::review::routing::upgrade(&p, 1);
        }
    }
    inject(&p, &mut m);
    fold(&p, &m).await;
    let expected = example("bridge/req.bridge.bind.v1.examples/ok/effort.json");
    let expected = &expected["body"];
    let rules_example = example("rules/doc.rules.v2.examples/ok/mix-effort.json");
    let efforts = &rules_example["mix"][0]["models"];
    let offers: Vec<_> = [0, 1]
        .into_iter()
        .map(|i| {
            json!({
                "model": expected["model"],
                "accounts": [expected["account"]],
                "effort": efforts[i]["effort"],
            })
        })
        .collect();
    revise(&p, "rules", "doc.rules.rules", |rules| {
        rules["mix"][0]["models"] = json!(offers);
    })
    .await;
    p.fixtures = p
        .fixtures
        .reply("req.bridge.bind.v1", Reply::refused("tree in use"));
    let answering = p.answer_requests(&unit).await;
    let result = dispatch().handle(&ctx, &m).await;
    assert_eq!(
        result,
        Handled::Refused("tree in use (requested effort xhigh)".into())
    );
    if legacy {
        row::edit(&p, |row| {
            let revision = &mut row["refused_offers"][0]["revision"];
            assert_eq!(revision[1], 1);
            revision.as_array_mut().unwrap().truncate(2);
        })
        .await;
    }
    let first = bind_requests(&p).remove(0).body;
    for field in ["number", "account", "model", "host", "effort"] {
        assert_eq!(first[field], expected[field], "{field}");
    }
    assert_eq!(first["worker"]["role"], expected["worker"]["role"]);
    assert!(answering.findings().is_empty());
    drop(answering);

    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", Reply::done());
    let answering = p.answer_requests(&unit).await;
    let refused = p
        .hub
        .stored()
        .into_iter()
        .map(|s| s.decode().unwrap())
        .find(|m| m.body["rule"] == "queue-bind-refused")
        .unwrap();
    assert_eq!(
        refused.body["reason"],
        "bind refused: tree in use (requested effort xhigh)"
    );
    for _ in 0..2 {
        assert_eq!(dispatch().handle(&ctx, &refused).await, Handled::Done);
    }
    let requests = bind_requests(&p);
    assert_eq!(requests.len(), 2);
    let second = &requests[1].body;
    assert_eq!(second["account"], first["account"]);
    assert_eq!(second["model"], first["model"]);
    assert_eq!(second["effort"], efforts[1]["effort"]);
    assert_eq!(assigned(&p), [FIRST]);
    assert!(answering.findings().is_empty());
    assert!(p.check_published(&unit).is_empty());
}

#[tokio::test]
async fn replay_of_a_parked_fallback_does_not_bind_when_room_opens() {
    let (mut p, unit, ctx, mut m) = setup().await;
    inject(&p, &mut m);
    fold(&p, &m).await;
    p.fixtures = p
        .fixtures
        .reply("req.bridge.bind.v1", Reply::refused("tree in use"));
    let answering = p.answer_requests(&unit).await;
    assert!(matches!(
        dispatch().handle(&ctx, &m).await,
        Handled::Refused(_)
    ));
    drop(answering);
    let refused = p
        .hub
        .stored()
        .into_iter()
        .map(|s| s.decode().unwrap())
        .find(|m| m.body["rule"] == "queue-bind-refused")
        .unwrap();
    roomy(&p, 0).await;
    assert_eq!(dispatch().handle(&ctx, &refused).await, Handled::Done);
    assert_eq!(waits_for(&p), [Value::Null, json!("hold")]);

    roomy(&p, 1).await;
    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", Reply::done());
    let answering = p.answer_requests(&unit).await;
    assert_eq!(dispatch().handle(&ctx, &refused).await, Handled::Done);
    assert_eq!(bind_requests(&p).len(), 1);
    assert!(assigned(&p).is_empty());
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn repeated_bind_refusals_are_no_progress() {
    let (mut p, unit, ctx, m) = setup().await;
    revise(&p, "rules", "doc.rules.rules", |rules| {
        rules["mix"][0]["models"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
        rules["mix"][0]["models"][0]["accounts"] = json!(["claude-a"]);
    })
    .await;
    p.fixtures = p
        .fixtures
        .reply("req.bridge.bind.v1", Reply::refused("tree in use"));
    let answering = p.answer_requests(&unit).await;
    let first = dispatch().handle(&ctx, &m).await;
    assert_eq!(first, Handled::Refused("tree in use".into()));
    let mut monitor = Monitor::default();
    let mut handled = 0;
    for _ in 0..10 {
        check_queue(&mut monitor, &ctx).await;
        for wake in work_events(&p, "evt.coordinator.decision").split_off(handled) {
            handled += 1;
            assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
        }
        // State folds each refusal, which writes the task document again.
        revise(&p, "state", "doc.state.task.ready", |_| ()).await;
        p.clock.advance(chrono::Duration::seconds(60));
    }
    assert!(!refused_offers(&p).is_empty());
    let mut seen = std::collections::BTreeSet::new();
    for request in bind_requests(&p) {
        let body = request.body;
        assert!(seen.insert((
            body["host"].to_string(),
            body["account"].to_string(),
            body["model"].to_string(),
            body["effort"].to_string(),
        )));
    }
    let alerts = work_events(&p, "evt.coordinator.alert");
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0].body["cause"], "progress");
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_wait_first_seen_with_an_offer_under_way_counts_from_then() {
    let (mut p, unit, ctx, m) = setup().await;
    // One account alone, so that the bind has no other to go to.
    revise(&p, "rules", "doc.rules.rules", |rules| {
        let models = &mut rules["mix"][0]["models"];
        models.as_array_mut().unwrap().truncate(1);
        models[0]["accounts"] = json!(["claude-a"]);
    })
    .await;
    p.fixtures = p
        .fixtures
        .reply("req.bridge.bind.v1", Reply::refused("tree in use"));
    let _answering = p.answer_requests(&unit).await;
    let first = dispatch().handle(&ctx, &m).await;
    assert_eq!(first, Handled::Refused("tree in use".into()));
    let mut monitor = Monitor::default();
    row::edit(&p, |row| row["awaits"] = json!(1)).await;
    check_queue(&mut monitor, &ctx).await;
    p.clock.advance(chrono::Duration::seconds(200));
    // The offer is refused, which writes the task document again.
    row::edit(&p, |row| {
        row.as_object_mut().unwrap().remove("awaits");
    })
    .await;
    revise(&p, "state", "doc.state.task.ready", |_| ()).await;
    p.clock.advance(chrono::Duration::seconds(120));
    check_queue(&mut monitor, &ctx).await;
    let alerts = work_events(&p, "evt.coordinator.alert");
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert_eq!(alerts[0].body["cause"], "progress");
}

#[tokio::test]
async fn silent_host_reprobe_updates_sibling_wait_until() {
    use hgl_ai_kit::{
        Clock,
        wait::{Debtor, Then},
    };
    let (mut p, unit, ctx, m) = setup().await;
    roomy(&p, 3).await;
    // Save task 66's pending bind on host-a before host-a goes silent.
    let task_66 = label(&p, &m, 2, ("hgl-ai", 66)).await;
    p.hub.cut("req.bridge.bind", 0);
    assert!(matches!(
        dispatch().handle(&ctx, &task_66).await,
        Handled::Stuck(_)
    ));

    // Task 2385 probes silent host-a and records it in BIND (`asked = true`).
    assert_eq!(
        with_silence(dispatch(), &p, &ctx, &m, "host-a").await,
        Handled::Done
    );
    // Redeliver task 66: its saved pending bind sees host-a is already silent
    // (`asked = false`) and joins BIND alongside task 2385.
    assert_eq!(dispatch().handle(&ctx, &task_66).await, Handled::Done);
    assert_tasks_covered(&ctx).await;

    let before_66 = crate::waiting::wait_of(&ctx, "hgl-ai", 66).await.unwrap();
    assert_eq!(before_66.on, "bind");
    assert_eq!(before_66.then, Then::Retry);
    assert_eq!(
        before_66.owed_by,
        Debtor::Unit {
            name: "bridge".into(),
            host: Some("host-a".into()),
        }
    );

    // Advance past the initial retry deadline and re-probe while host-a stays silent.
    p.clock.advance(chrono::Duration::seconds(300));
    let due = binds_due(&p, &ctx, 1).await.remove(0);
    assert_eq!(
        with_silence(dispatch(), &p, &ctx, &due, "host-a").await,
        Handled::Done
    );
    assert_tasks_covered(&ctx).await;

    for issue in [FIRST, 66] {
        let w = crate::waiting::wait_of(&ctx, "hgl-ai", issue)
            .await
            .unwrap();
        assert_eq!(w.on, "bind");
        assert_eq!(w.then, Then::Retry);
        assert!(
            w.until > p.clock.now(),
            "task {issue} until {} <= now {}",
            w.until,
            p.clock.now()
        );
    }
    let after_66 = crate::waiting::wait_of(&ctx, "hgl-ai", 66).await.unwrap();
    assert!(after_66.until > before_66.until);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}
