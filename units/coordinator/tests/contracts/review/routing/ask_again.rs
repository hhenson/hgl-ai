//! `override step TASK review`: the operator has a reviewer asked again
//! (#3722).
use super::*;
use super::{
    landing::{asked, give, keeps_contracts, landed, lands, queue},
    originals::revoke,
    report::{blocked, reviewer_idle, seated},
};
use crate::step::{CutNote, over, refusal, request, set_aside};
use hgl_ai_kit::way::{Override, WayOutcome};

const WHY: &str = "the builder is back";
const SEAT: &str = "doc.bridge.seat.worker.review.demo.12";

pub(super) fn step(id: &str, edit: impl FnOnce(&mut Value)) -> Message {
    let mut m = request(id, 12, json!({"step":"review"}));
    m.body["item"] = json!({"repo":"demo","issue":12,"pr":40,"head":HEAD});
    edit(&mut m.body);
    m
}

pub(super) async fn take(d: &Dispatch, ctx: &Ctx, m: &Message) -> WayOutcome {
    let ov: Override = serde_json::from_value(m.body.clone()).unwrap();
    d.way_or_later(ctx, m, &ov).await.unwrap()
}

/// A change that lands on one clean receipt, and its request to a reviewer
/// that is bound.
async fn under_review() -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, _) = setup_route(14, true, false).await;
    upgrade(&p, 20);
    let answering = p.answer_requests(&unit).await;
    let mut m = ready(0, HEAD, Some(40));
    m.env.id = "ready-1".into();
    inject(&p, &mut m);
    give(&ctx, &m).await;
    assert!(answering.findings().is_empty());
    let ask = asks(&p).pop().unwrap();
    seated(&p, &ask).await;
    (p, unit, ctx, ask)
}

async fn clean(p: &Player, ctx: &Ctx, note: &Message) {
    let mut m = receipt(note, 0, NEON, "clean");
    m.env.id = format!("clean-{}", note.place.seq);
    inject(p, &mut m);
    give(ctx, &m).await;
}

#[tokio::test]
async fn a_reviewer_that_stands_still_is_asked_again_and_its_receipt_lands_the_change() {
    for how in ["stalled", "blocked"] {
        let (mut p, unit, ctx, first) = under_review().await;
        let answering = p.answer_requests(&unit).await;
        let stop = match how {
            "stalled" => reviewer_idle(&p, "stop-1", &first),
            _ => blocked(&p, "stop-1", Some(json!(first.env.recipient().unwrap()))),
        };
        give(&ctx, &stop).await;
        over(&p, &first).await;
        assert_eq!(asks(&p).len(), 1, "{how}");

        let ask = step("ov-1", |_| ());
        for _ in 0..2 {
            let aside = set_aside(take(&lands(), &ctx, &ask).await);
            assert_eq!(aside, Vec::<String>::new());
        }
        let notes = asks(&p);
        assert_eq!(notes.len(), 2, "{how}");
        let second = &notes[1];
        assert_ne!(second.env.id, first.env.id);
        assert_eq!(second.env.recipient(), first.env.recipient());
        assert_eq!(second.body["review"], first.body["review"]);
        assert!(second.body["text"].as_str().unwrap().contains(WHY));
        let about = second.env.about.as_ref().unwrap();
        assert_eq!((about.pr, about.head.as_deref()), (Some(40), Some(HEAD)));

        let steps = decisions(&p, "review");
        assert_eq!(steps.len(), 2);
        let decision = &steps[1];
        assert_eq!(about.step.as_ref(), Some(&decision.env.id));
        assert_eq!(decision.body["rule"], "override");
        assert_eq!(decision.body["override"], json!({"request":"ov-1"}));
        assert_eq!(decision.body["supersedes"], steps[0].env.id);
        assert_eq!(decision.body["note"]["id"], second.env.id);
        assert_eq!(decision.body["note"]["seq"], second.place.seq);
        assert_eq!(decision.body["worker"], json!(second.env.recipient()));
        assert!(decision.body["reason"].as_str().unwrap().ends_with(WHY));
        assert_eq!(all(&p, "req.bridge.bind").len(), 1);

        assert!(asked(&p).is_empty());
        clean(&p, &ctx, second).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2), "{how}");
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_receipt_for_either_note_counts_and_the_other_adds_nothing() {
    for late in [0, 1] {
        let (p, unit, ctx, first) = under_review().await;
        let answering = p.answer_requests(&unit).await;
        over(&p, &first).await;
        set_aside(take(&lands(), &ctx, &step("ov-1", |_| ())).await);
        let notes = asks(&p);
        clean(&p, &ctx, &notes[1 - late]).await;
        assert_eq!(asked(&p).len(), 1);
        queue(&p, asked(&p).first()).await;
        clean(&p, &ctx, &notes[late]).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
        assert!(decisions(&p, "escalate").is_empty());
        assert!(answering.findings().is_empty());
    }
}

/// The new request is the one that stands: a second stall is told, and the
/// next step waits for its note.
#[tokio::test]
async fn the_new_request_stands_in_place_of_the_old_one() {
    let (p, _, ctx, first) = under_review().await;
    over(&p, &first).await;
    set_aside(take(&lands(), &ctx, &step("ov-1", |_| ())).await);
    let second = asks(&p).pop().unwrap();
    let why = refusal(take(&lands(), &ctx, &step("ov-2", |_| ())).await);
    assert!(why.contains(&second.env.id), "{why}");
    let stalled = || {
        let mut said = decisions(&p, "escalate");
        said.retain(|m| m.body["rule"] == "worker-stalled");
        said.len()
    };
    give(&ctx, &reviewer_idle(&p, "idle-1", &first)).await;
    assert_eq!(stalled(), 0);
    give(&ctx, &reviewer_idle(&p, "idle-2", &second)).await;
    assert_eq!(stalled(), 1);
    over(&p, &second).await;
    set_aside(take(&lands(), &ctx, &step("ov-2", |_| ())).await);
    let steps = decisions(&p, "review");
    assert_eq!((asks(&p).len(), steps.len()), (3, 3));
    assert_eq!(steps[2].body["supersedes"], steps[1].env.id);
}

#[tokio::test]
async fn a_step_that_cannot_be_taken_is_refused_with_the_reason() {
    let (p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    let refused = async |edit: fn(&mut Value)| {
        let why = refusal(take(&lands(), &ctx, &step("ov-1", edit)).await);
        assert_eq!(asks(&p).len(), 1, "{why}");
        why
    };
    let why = refused(|_| ()).await;
    assert!(why.contains(&first.env.id), "{why}");
    over(&p, &first).await;

    let bridge = async |edit: fn(&mut Value)| revise(&p, "bridge.host-b", SEAT, edit).await;
    bridge(|d| d["turn"] = json!({"id":"20261218T170000Z-host-b-now"})).await;
    let why = refused(|_| ()).await;
    assert!(why.contains("20261218T170000Z-host-b-now"), "{why}");
    bridge(|d| {
        d.as_object_mut().unwrap().remove("turn");
    })
    .await;

    for (edit, part) in [
        (
            (|b: &mut Value| b["item"]["head"] = json!(NEXT)) as fn(&mut Value),
            HEAD,
        ),
        (|b| b["item"]["pr"] = json!(41), "pull request 40"),
        (
            |b| b["value"]["account"] = json!("codex-b"),
            "\"account\" is not served yet",
        ),
        (
            |b| b["value"]["to"] = json!("rev-1"),
            "\"to\" is not served yet",
        ),
        (
            |b| b["value"]["over"] = json!(true),
            "\"over\" is not served yet",
        ),
        (
            |b| {
                b["item"].as_object_mut().unwrap().remove("head");
            },
            "not an override",
        ),
    ] {
        let why = refused(edit).await;
        assert!(why.contains(part), "{part}: {why}");
    }

    // A Ready at a head that the forge has yet to state.
    let mut next = ready(0, NEXT, Some(40));
    next.env.id = "ready-2".into();
    inject(&p, &mut next);
    give(&ctx, &next).await;
    let why = refused(|_| ()).await;
    assert!(why.contains(NEXT), "{why}");

    // Bound anew since the request.
    let (p, unit, ctx, first) = under_review().await;
    let _answering = p.answer_requests(&unit).await;
    over(&p, &first).await;
    revise(&p, "bridge.host-b", SEAT, |d| {
        let mut b = d["bindings"][0].clone();
        b["number"] = json!(2);
        d["bindings"].as_array_mut().unwrap().push(b);
    })
    .await;
    let why = refusal(take(&lands(), &ctx, &step("ov-1", |_| ())).await);
    assert!(why.contains("in the binding that was asked"), "{why}");
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_answered_request_and_a_task_that_is_over_are_refused() {
    let (p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    over(&p, &first).await;
    clean(&p, &ctx, &first).await;
    let why = refusal(take(&lands(), &ctx, &step("ov-1", |_| ())).await);
    assert!(why.contains("no review request stands"), "{why}");
    let mut end = landed(0);
    end.env.id = "landed-1".into();
    inject(&p, &mut end);
    give(&ctx, &end).await;
    let why = refusal(take(&lands(), &ctx, &step("ov-2", |_| ())).await);
    assert!(why.contains("the task is over"), "{why}");
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

/// Stop at each write in turn. The same request finishes the step, and so
/// does the next event that routes the task.
#[tokio::test]
async fn a_restart_at_any_write_asks_once() {
    let once = HostFile::new("ask-again");
    once.set("step_tries = 1");
    for by_event in [false, true] {
        for (point, after, saved) in [
            ("doc.coordinator.steps", 0, false),
            ("doc.coordinator.steps", 1, true),
            ("doc.coordinator.pool", 0, false),
            ("doc.coordinator.pool", 1, true),
            ("note", 0, true),
            ("note", 1, true),
            ("evt.coordinator.decision", 0, true),
        ] {
            let at = format!("{by_event} {point} {after}");
            let (p, unit, ctx, first) = under_review().await;
            let answering = p.answer_requests(&unit).await;
            over(&p, &first).await;
            let mut d = once.start(lands());
            if point == "note" {
                d.notes = Arc::new(CutNote(after == 1));
            } else {
                p.hub.cut(point, after);
            }
            let ask = step("ov-1", |_| ());
            let why = refusal(take(&d, &ctx, &ask).await);
            assert!(why.contains("no outcome after 1 tries"), "{at}: {why}");
            if by_event {
                let mut rules = changed(0);
                rules.env.id = "rules-1".into();
                inject(&p, &mut rules);
                give(&ctx, &rules).await;
                assert_eq!(asks(&p).len(), 1 + usize::from(saved), "{at}");
            }
            for _ in 0..2 {
                set_aside(take(&lands(), &ctx, &ask).await);
            }
            let notes = asks(&p);
            assert_eq!(notes.len(), 2, "{at}");
            assert_eq!(decisions(&p, "review").len(), 2, "{at}");
            clean(&p, &ctx, &notes[1]).await;
            assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2), "{at}");
            assert!(answering.findings().is_empty(), "{at}");
        }
    }
}

/// A push comes before the note is out: the old request is not repeated.
#[tokio::test]
async fn a_cut_step_whose_head_has_gone_sends_nothing_and_says_so() {
    for cut in [false, true] {
        head_has_gone(cut).await;
    }
}

/// With `cut`, the unit stops before the refusal is on record.
async fn head_has_gone(cut: bool) {
    let once = HostFile::new("ask-again-gone");
    once.set("step_tries = 1");
    let (p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    over(&p, &first).await;
    let d = Dispatch {
        notes: Arc::new(CutNote(false)),
        ..once.start(lands())
    };
    let ask = step("ov-1", |_| ());
    let why = refusal(take(&d, &ctx, &ask).await);
    assert!(why.contains("no outcome after 1 tries"), "{why}");
    let mut push = pr(0, "synchronized-with-files", NEXT, Some(12));
    push.env.id = "push-1".into();
    push.body["push"] = json!(1);
    inject(&p, &mut push);
    if cut {
        p.hub.cut("evt.coordinator.decision", 0);
        let first = lands().handle(&ctx, &push).await;
        assert!(matches!(first, Handled::Stuck(_)), "{first:?}");
    }
    give(&ctx, &push).await;
    assert_eq!(asks(&p).len(), 1);
    let mut said = decisions(&p, "park");
    said.retain(|m| m.body["rule"] == "override");
    assert_eq!(said.len(), 1);
    let why = refusal(take(&lands(), &ctx, &ask).await);
    assert!(why.contains(NEXT), "{why}");
    assert!(answering.findings().is_empty());
}

/// The reviewer's late receipt is folded before the step is finished.
#[tokio::test]
async fn a_cut_step_whose_request_is_answered_meanwhile_sends_nothing() {
    let once = HostFile::new("ask-again-answered");
    once.set("step_tries = 1");
    for (verdict, expired) in [
        ("clean", false),
        ("findings", false),
        ("clean", true),
        ("findings", true),
    ] {
        let (p, unit, ctx, first) = under_review().await;
        let answering = p.answer_requests(&unit).await;
        over(&p, &first).await;
        if expired {
            p.hub.remove(&first.place);
        }
        let d = Dispatch {
            notes: Arc::new(CutNote(false)),
            ..once.start(lands())
        };
        let ask = step("ov-1", |_| ());
        let why = refusal(take(&d, &ctx, &ask).await);
        assert!(why.contains("no outcome after 1 tries"), "{why}");
        let mut late = receipt(&first, 0, NEON, verdict);
        late.env.id = "late-1".into();
        inject(&p, &mut late);
        for _ in 0..2 {
            give(&ctx, &late).await;
        }
        assert_eq!(asks(&p).len(), usize::from(!expired), "{verdict} {expired}");
        assert_eq!(decisions(&p, "review").len(), 1, "{verdict}");
        let lands_now = usize::from(verdict == "clean");
        assert_eq!(asked(&p).len(), lands_now, "{verdict}");
        assert_eq!(all(&p, "note.sendback").len(), 1 - lands_now, "{verdict}");
        let mut said = decisions(&p, "park");
        said.retain(|m| m.body["rule"] == "override");
        assert_eq!(said.len(), 1, "{verdict}");
        let why = said[0].body["reason"].as_str().unwrap();
        assert!(why.contains("has answered"), "{why}");
        let why = refusal(take(&lands(), &ctx, &ask).await);
        assert!(why.contains("no review request stands"), "{why}");
        assert_eq!(asks(&p).len(), usize::from(!expired), "{verdict} {expired}");
        assert!(answering.findings().is_empty());
    }
}

/// The receipt for the first note comes while a second repeat is cut.
#[tokio::test]
async fn a_cut_second_repeat_sends_nothing_once_the_first_note_is_answered() {
    let once = HostFile::new("ask-again-chain");
    once.set("step_tries = 1");
    let (p, unit, ctx, first) = under_review().await;
    let answering = p.answer_requests(&unit).await;
    over(&p, &first).await;
    set_aside(take(&lands(), &ctx, &step("ov-1", |_| ())).await);
    over(&p, &asks(&p)[1]).await;
    let d = Dispatch {
        notes: Arc::new(CutNote(false)),
        ..once.start(lands())
    };
    let why = refusal(take(&d, &ctx, &step("ov-2", |_| ())).await);
    assert!(why.contains("no outcome after 1 tries"), "{why}");
    clean(&p, &ctx, &first).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
    assert_eq!(decisions(&p, "review").len(), 2);
    assert_eq!(not_asked(&p), 1);
    assert!(answering.findings().is_empty());
}

/// How often a repeat did not go out, since the reviewer has answered.
fn not_asked(p: &Player) -> usize {
    let mut said = decisions(p, "park");
    said.retain(|m| m.body["reason"].as_str().unwrap().contains("has answered"));
    said.len()
}

/// An answer without credit from before the step does not hide a later one.
#[tokio::test]
async fn a_cut_repeat_sends_nothing_once_a_later_answer_comes() {
    let once = HostFile::new("ask-again-later");
    once.set("step_tries = 1");
    let (p, _, ctx, first) = under_review().await;
    over(&p, &first).await;
    let answer = |id: &str| {
        let mut m = receipt(&first, 0, NEON, "clean");
        m.env.id = id.into();
        inject(&p, &mut m);
        m
    };
    let void = answer("void-1");
    let revoked = || revoke("bridge.host-b", void.place.seq);
    assert_eq!(revoked().handle(&ctx, &void).await, Handled::Done);
    let d = Dispatch {
        notes: Arc::new(CutNote(false)),
        ..once.start(revoked())
    };
    let why = refusal(take(&d, &ctx, &step("ov-1", |_| ())).await);
    assert!(why.contains("no outcome after 1 tries"), "{why}");
    let later = answer("later-1");
    assert_eq!(revoked().handle(&ctx, &later).await, Handled::Done);
    assert_eq!(asks(&p).len(), 1);
    assert_eq!(not_asked(&p), 1);
}

/// Its sender is revoked, so the request stands and can be repeated.
#[tokio::test]
async fn a_request_whose_answer_earns_no_credit_can_be_repeated() {
    let (p, _, ctx, first) = under_review().await;
    over(&p, &first).await;
    let mut void = receipt(&first, 0, NEON, "clean");
    void.env.id = "void-1".into();
    inject(&p, &mut void);
    let d = revoke("bridge.host-b", void.place.seq);
    assert_eq!(d.handle(&ctx, &void).await, Handled::Done);
    assert_eq!(asks(&p).len(), 1);
    set_aside(take(&d, &ctx, &step("ov-1", |_| ())).await);
    assert_eq!(asks(&p).len(), 2);
}
