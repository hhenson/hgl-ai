//! A head that the forge says does not merge with `main` goes back before any
//! lander is asked (hgl-ai#4428).
use super::super::landing::restored::{remake, unmark};
use super::*;
use crate::step::{assign, over, request, set_aside, take};

const LATER: &str = "b2c3d4e5f60718293a4b5c6d7e8f901122334455";
const LOST: &str = "missing complete head comparison";

/// The service with a forge adaptor whose word on a conflict is final.
fn trusting() -> (HostFile, Dispatch) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT_FILE: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
    let file = HostFile::new(&format!("unmergeable-{n}"));
    file.set("forge_conflicts = 1");
    let d = file.start(service());
    (file, d)
}

async fn play(ctx: &Ctx, m: &Message) {
    let (_file, d) = trusting();
    let done = d.handle(ctx, m).await;
    assert_eq!(done, Handled::Done, "{} {}", m.env.kind, m.place.seq);
}

/// The forge's snapshot of the pull request, with no comparison.
fn stated(seq: u64, mergeable: Value) -> Message {
    let mut m = pr(seq, "opened", HEAD, None);
    m.body = json!({"kind":"pull-request-opened","mergeable":mergeable});
    m
}

/// A push whose Ready the forge puts off: it never states the comparison.
async fn put_off() -> (Player, UnitToml, Ctx) {
    let mut w = writer(3);
    w.body["family"] = json!("gpt");
    let (p, unit, ctx) = setup_unopened(19, true, Some(MAIN), Some(w)).await;
    pushed(&ctx).await;
    (p, unit, ctx)
}

fn bases(p: &Player) -> Vec<Value> {
    let notes = all(p, "note.sendback");
    notes
        .iter()
        .map(|n| n.body["conflict"]["base"].clone())
        .collect()
}

#[tokio::test]
async fn a_ready_that_the_forge_cannot_confirm_goes_back_with_the_main_to_merge() {
    for ready_first in [true, false] {
        let (mut p, unit, ctx) = put_off().await;
        let answering = p.answer_requests(&unit).await;
        let (first, last) = if ready_first {
            (ready(7, HEAD, Some(40)), stated(8, json!(false)))
        } else {
            (stated(7, json!(false)), ready(8, HEAD, Some(40)))
        };
        play(&ctx, &first).await;
        assert!(all(&p, "note.sendback").is_empty());
        play(&ctx, &last).await;
        assert_eq!(one(&ctx).await.choice.unwrap_err(), LOST);
        for m in [&first, &last, &changed(9)] {
            play(&ctx, m).await;
        }
        let (decision, note) = sent_back(&p, ["note", "decision"]);
        assert_eq!(decision.body["rule"], "merge-conflict");
        assert_eq!(note.env.recipient(), Some(author()));
        assert_eq!(note.body["conflict"], json!({"base":MAIN}));
        assert!(text(&note).contains("the forge at EVT"), "{}", text(&note));
        assert!(asks(&p).is_empty());
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_member_turn_includes_main_only_when_the_forge_conflict_is_newer() {
    for forge_last in [false, true] {
        let mut w = writer(3);
        w.body["family"] = json!("gpt");
        let (mut p, unit, ctx) = setup_unopened(19, true, Some(MAIN), Some(w)).await;
        let answering = p.answer_requests(&unit).await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["lander"]["group_conflict"]["demo"] = json!("turn");
        })
        .await;
        // Deliver the refusal before ownership is known in both EVT orders.
        let mut member = refused(if forge_last { 7 } else { 8 }, "CONFLICT", "blocked");
        member.body["blocking_member"] = json!({"pr":41,"head":NEXT,"request":"member"});
        play(&ctx, &member).await;
        play(&ctx, &pr(5, "opened-with-files", HEAD, Some(12))).await;
        play(&ctx, &pr(6, "read", HEAD, Some(12))).await;
        play(&ctx, &stated(if forge_last { 8 } else { 7 }, json!(false))).await;
        play(&ctx, &ready(9, HEAD, Some(40))).await;
        let (_, note) = sent_back(&p, ["note", "decision"]);
        assert!(text(&note).contains("demo#41 in the landing group"));
        assert_eq!(text(&note).contains("the forge at EVT"), forge_last);
        if forge_last {
            assert_eq!(note.body["conflict"], json!({"base": MAIN}));
        } else {
            assert!(note.body.get("conflict").is_none());
        }
        // Clearing the forge conflict leaves the member turn in force.
        play(&ctx, &stated(10, json!(true))).await;
        assert!(asks(&p).is_empty());
        assert_eq!(all(&p, "note.sendback").len(), 1);
        assert!(answering.findings().is_empty());
        assert!(p.check_published(&unit).is_empty());
    }
}

#[tokio::test]
async fn a_change_in_review_goes_back_and_asks_for_no_further_review() {
    let (mut p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    play(&ctx, &stated(8, json!(false))).await;
    play(&ctx, &receipt(&asks(&p)[0], 10, NEON, "clean")).await;
    let (decision, note) = sent_back(&p, ["note", "decision"]);
    assert_eq!(decision.body["rule"], "merge-conflict");
    assert_eq!(note.body["conflict"], json!({"base":MAIN}));
    assert_eq!(asks(&p).len(), 1);
    // The lander's own refusal of the same head adds no second note.
    play(&ctx, &refused(11, "CONFLICT", "blocked")).await;
    assert_eq!(bases(&p), [MAIN]);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_head_that_merges_a_draft_and_an_unknown_main_send_nothing_back() {
    for case in ["merges", "unknown", "merges again", "draft", "no main"] {
        let main = (case != "no main").then_some(MAIN);
        let (p, unit, ctx, _) = setup_with_main(19, true, false, main).await;
        let answering = p.answer_requests(&unit).await;
        let mut events = match case {
            "merges" => vec![stated(8, json!(true))],
            "unknown" => vec![stated(8, Value::Null)],
            "merges again" => vec![stated(8, json!(false)), stated(9, json!(true))],
            "draft" => {
                let mut read = pr(8, "read", HEAD, Some(12));
                read.body["draft"] = json!(true);
                vec![read, stated(9, json!(false))]
            }
            _ => vec![stated(8, json!(false))],
        };
        // The Ready comes last, so that only what stands then is judged.
        events.push(ready(10, HEAD, Some(40)));
        for m in &events {
            play(&ctx, m).await;
        }
        assert!(all(&p, "note.sendback").is_empty(), "{case}");
        assert!(decisions(&p, "sendback").is_empty(), "{case}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_head_that_stays_goes_back_once_for_each_newer_main_it_conflicts_with() {
    let (mut p, unit, ctx) = put_off().await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &ready(7, HEAD, Some(40))).await;
    play(&ctx, &stated(8, json!(false))).await;
    let (first, note) = sent_back(&p, ["note", "decision"]);
    // The forge can have checked the newer one, which is heard of only now. Its
    // author still has the first note.
    play(&ctx, &status(9, NEXT)).await;
    play(&ctx, &changed(10)).await;
    assert_eq!(bases(&p), [MAIN]);
    over(&p, &note).await;
    for seq in [11, 12] {
        play(&ctx, &changed(seq)).await;
        assert_eq!(bases(&p), [MAIN, NEXT]);
    }
    // The same statement corrects the base once. The next one names it again.
    over(&p, &all(&p, "note.sendback")[1]).await;
    play(&ctx, &status(13, LATER)).await;
    play(&ctx, &changed(14)).await;
    assert_eq!(bases(&p), [MAIN, NEXT]);
    for m in [stated(15, json!(false)), changed(16)] {
        play(&ctx, &m).await;
        assert_eq!(bases(&p), [MAIN, NEXT, LATER]);
    }
    let said = decisions(&p, "sendback");
    assert_eq!(said.len(), 3);
    assert_eq!(said[1].body["supersedes"], json!(first.env.id));
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_head_that_the_forge_had_not_checked_yet_goes_on_to_its_review() {
    // EVT can be made again before the second word, which then has a lower place.
    for (first, remade) in [(7, false), (80, true)] {
        let (mut p, unit, ctx, _) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        // Forgejo says false also while it checks, then true at the same head.
        play(&ctx, &stated(first, json!(false))).await;
        play(&ctx, &ready(first + 1, HEAD, Some(40))).await;
        sent_back(&p, ["note", "decision"]);
        assert!(asks(&p).is_empty());
        if remade {
            remake(&p);
        }
        for m in [stated(9, json!(true)), changed(10)] {
            play(&ctx, &m).await;
            assert_eq!(asks(&p).len(), 1, "{remade}");
        }
        assert_eq!(bases(&p), [MAIN]);
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// The adaptor of today passes on what the forge says while it still checks.
#[tokio::test]
async fn by_default_the_forges_word_alone_sends_nothing_back() {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    super::play(&ctx, &m).await;
    super::play(&ctx, &stated(8, json!(false))).await;
    super::play(&ctx, &changed(9)).await;
    assert!(all(&p, "note.sendback").is_empty());
    assert_eq!(asks(&p).len(), 1);
    // A Ready that the forge puts off waits, as before.
    let (p, _, ctx) = put_off().await;
    super::play(&ctx, &ready(7, HEAD, Some(40))).await;
    super::play(&ctx, &stated(8, json!(false))).await;
    assert_eq!(one(&ctx).await.choice.unwrap_err(), LOST);
    assert!(all(&p, "note.sendback").is_empty());
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_restart_after_each_write_sends_the_unconfirmed_ready_back_once() {
    for (point, after) in [
        ("doc.coordinator.pool", 0),
        ("doc.coordinator.pool", 1),
        ("inbox", 0),
        ("inbox-ack", 0),
        ("evt.coordinator.decision", 0),
    ] {
        let (p, unit, ctx) = put_off().await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &ready(7, HEAD, Some(40))).await;
        let conflict = stated(8, json!(false));
        let (_file, d) = trusting();
        stopped_by(d, &p, &ctx, &conflict, point, after).await;
        play(&ctx, &conflict).await;
        play(&ctx, &changed(9)).await;
        sent_back(&p, ["note", "decision"]);
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn the_operators_assign_takes_the_merge_that_the_forge_alone_knows_of() {
    // `gated`: a gate that ran later shows that the head merges.
    for gated in [false, true] {
        let (mut p, unit, ctx) = put_off().await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &stated(7, json!(false))).await;
        play(&ctx, &status(8, NEXT)).await;
        if gated {
            play(&ctx, &refused(9, "BLOCKED", "checks_failed")).await;
        }
        // With no Ready nothing goes back by itself.
        assert!(all(&p, "note.sendback").is_empty());
        let mut ask = request("ov-1", 12, assign());
        ask.body["item"]["repo"] = json!("demo");
        set_aside(take(&ctx, &ask).await);
        set_aside(take(&ctx, &ask).await);
        let plain = all(&p, "note.assign");
        if gated {
            assert_eq!((plain.len(), bases(&p).len()), (1, 0));
        } else {
            assert!(plain.is_empty());
            assert_eq!(bases(&p), [NEXT]);
            let note = &all(&p, "note.sendback")[0];
            assert_eq!(note.env.recipient(), Some(author()));
            let about = note.env.about.as_ref().unwrap();
            assert_eq!((about.pr, about.head.as_deref()), (Some(40), Some(HEAD)));
        }
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// Sent back for a statement at 80, and once more for the `main` named at 90.
/// The author has had both notes.
async fn corrected() -> (Player, UnitToml, Ctx, Answering) {
    let (p, unit, ctx) = put_off().await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &ready(7, HEAD, Some(40))).await;
    play(&ctx, &stated(80, json!(false))).await;
    let (_, note) = sent_back(&p, ["note", "decision"]);
    over(&p, &note).await;
    play(&ctx, &status(90, NEXT)).await;
    play(&ctx, &changed(91)).await;
    assert_eq!(bases(&p), [MAIN, NEXT]);
    over(&p, &all(&p, "note.sendback")[1]).await;
    (p, unit, ctx, answering)
}

#[tokio::test]
async fn a_statement_of_an_earlier_evt_corrects_the_base_no_second_time() {
    let (mut p, unit, ctx, answering) = corrected().await;
    remake(&p);
    for m in [status(53, LATER), changed(54)] {
        play(&ctx, &m).await;
        assert_eq!(bases(&p), [MAIN, NEXT]);
    }
    // The forge says it again, and so names the newer one.
    play(&ctx, &stated(55, json!(false))).await;
    assert_eq!(bases(&p), [MAIN, NEXT, LATER]);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_statement_of_todays_evt_is_due_the_main_that_comes_after_it() {
    for marked in [true, false] {
        let (mut p, unit, ctx, answering) = corrected().await;
        if !marked {
            unmark(&ctx).await;
        }
        remake(&p);
        // Today's EVT is past the place of the old `main` already. There another
        // repository has the same one.
        upgrade(&p, 88);
        let mut other = status(0, NEXT);
        other.env.id = "other-main".into();
        other.env.about.as_mut().unwrap().repo = Some("other".into());
        other.body["repo"] = json!("other");
        inject(&p, &mut other);
        assert_eq!(other.place.seq, 90);
        upgrade(&p, 100);
        play(&ctx, &stated(55, json!(false))).await;
        assert_eq!(bases(&p), [MAIN, NEXT], "{marked}");
        play(&ctx, &status(60, LATER)).await;
        play(&ctx, &changed(61)).await;
        assert_eq!(bases(&p), [MAIN, NEXT, LATER], "{marked}");
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}
