//! An architect's objection at a head goes back to the author, and a new
//! sign-off request at that head names it (#6103).
use super::super::landing::{asked, give};
use super::disputes::{WORDS, answer, said, waits};
use super::*;

const WHY: &str = "[claude] (arch) Withheld.\n`src/a.rs:3` breaks the agreed design.";

/// What makes an objection another message.
type Change = fn(&mut Message);

/// An architect's word against HEAD, before EVT holds it.
fn against(id: &str) -> Message {
    let mut m = event("roles/evt.roles.blocked.v1.examples/ok/blocked", 0);
    m.env.id = id.into();
    m.env.seat = Some("arch".into());
    m.env.role = Some("architect".into());
    let about = m.env.about.as_mut().unwrap();
    about.pr = Some(40);
    about.head = Some(HEAD.into());
    m.body["text"] = json!(WHY);
    m
}

fn objects(p: &Player, id: &str) -> Message {
    let mut m = against(id);
    inject(p, &mut m);
    m
}

fn signs(p: &Player, id: &str) -> Message {
    let mut m = arch(0, HEAD);
    m.env.id = id.into();
    m.body["evidence"] = json!(format!("{id}: read at this head."));
    inject(p, &mut m);
    m
}

fn requests(p: &Player) -> Vec<Message> {
    all(p, "note.signoff")
}

/// Reviewed clean at HEAD, with the architect asked for the sign-off.
async fn reviewed() -> (Player, UnitToml, Ctx, Answering) {
    let (p, unit, ctx, _) = setup_route(14, true, true).await;
    upgrade(&p, 20);
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
    give(&ctx, &answer(&p, &asks(&p)[0], "review", NEON, "clean")).await;
    assert_eq!((requests(&p).len(), asked(&p).len()), (1, 0));
    (p, unit, ctx, answering)
}

#[tokio::test]
async fn an_objection_goes_to_the_author_and_a_dispute_asks_for_a_signoff_that_names_it() {
    let (mut p, unit, ctx, _a) = reviewed().await;
    let objection = objects(&p, "objection-1");
    give(&ctx, &objection).await;
    give(&ctx, &objection).await;
    let (decision, note) = sent_back(&p, ["note", "decision"]);
    assert_eq!(decision.body["rule"], "receipt-findings");
    assert_eq!(note.env.recipient(), Some(author()));
    let place = format!("EVT {}", objection.place.seq);
    for part in [
        "an architect's objection",
        place.as_str(),
        "\n> `src/a.rs:3` breaks the agreed design.",
    ] {
        assert!(text(&note).contains(part), "{part}: {}", text(&note));
    }
    assert!(!text(&note).contains("review findings"));
    // The author has it, so the architect is not asked meanwhile.
    assert_eq!((requests(&p).len(), asked(&p).len()), (1, 0));

    let again = said(&p, "ready-2", HEAD, WORDS);
    give(&ctx, &again).await;
    give(&ctx, &again).await;
    let mut rules = changed(0);
    rules.env.id = "rules-again".into();
    inject(&p, &mut rules);
    give(&ctx, &rules).await;
    let notes = requests(&p);
    assert_eq!((notes.len(), waits(&p)), (2, 0));
    let ready = format!("EVT {}", again.place.seq);
    for part in [
        place.as_str(),
        ready.as_str(),
        "\n> `src/a.rs:3` breaks the agreed design.",
        "\n> The finding on `src/a.rs:3` is wrong: see main.",
    ] {
        assert!(text(&notes[1]).contains(part), "{part}");
    }
    assert!(asked(&p).is_empty());

    give(&ctx, &signs(&p, "signed")).await;
    assert_eq!((requests(&p).len(), asked(&p).len()), (2, 1));
    // The reviewer has nothing to do with it.
    assert_eq!(asks(&p).len(), 1);
    assert_eq!(all(&p, "note.sendback").len(), 1);
    assert!(decisions(&p, "escalate").is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn an_objection_after_a_dispute_goes_back_once_and_then_waits_for_a_new_head() {
    let (mut p, unit, ctx, _a) = reviewed().await;
    give(&ctx, &objects(&p, "objection-1")).await;
    give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
    assert_eq!(requests(&p).len(), 2);
    give(&ctx, &objects(&p, "objection-2")).await;
    let backs = all(&p, "note.sendback");
    assert_eq!(backs.len(), 2);
    let only = "only a new head enters review again";
    assert!(!text(&backs[0]).contains(only));
    assert!(text(&backs[1]).contains(only));
    give(&ctx, &said(&p, "ready-3", HEAD, WORDS)).await;
    assert_eq!((requests(&p).len(), waits(&p)), (2, 1));
    assert_eq!(all(&p, "note.sendback").len(), 2);
    assert!(asked(&p).is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn an_objection_after_the_land_ask_makes_no_request_that_leaves_it_out() {
    let (mut p, unit, ctx, _a) = reviewed().await;
    give(&ctx, &signs(&p, "signed")).await;
    assert_eq!(asked(&p).len(), 1);
    let objection = objects(&p, "objection-1");
    give(&ctx, &objection).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);
    // The lander says that it finds no signoff that counts, and not why.
    let mut unmet = status(0, MAIN);
    unmet.env.id = "unsigned".into();
    unmet.body["request"] = json!(asked(&p)[0].env.id);
    let lines = unmet.body["lines"].as_array_mut().unwrap();
    let line = lines.iter_mut().find(|l| l["name"] == "sign-off").unwrap();
    line["status"] = json!("missing");
    inject(&p, &mut unmet);
    give(&ctx, &unmet).await;
    assert_eq!(requests(&p).len(), 1);
    give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
    let notes = requests(&p);
    assert_eq!(notes.len(), 2);
    let place = format!("EVT {}", objection.place.seq);
    assert!(text(&notes[1]).contains(&place));
    give(&ctx, &signs(&p, "signed-again")).await;
    assert_eq!(requests(&p).len(), 2);
    assert_eq!(all(&p, "note.sendback").len(), 1);
    assert!(decisions(&p, "escalate").is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn an_objection_after_a_reviewers_findings_is_told_before_it_is_disputed() {
    let (mut p, unit, ctx, _) = setup_route(14, true, true).await;
    upgrade(&p, 20);
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
    give(&ctx, &answer(&p, &asks(&p)[0], "finding", NEON, "findings")).await;
    give(&ctx, &objects(&p, "objection-1")).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);
    // The author disputes what it was sent, and gets the objection.
    give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
    let backs = all(&p, "note.sendback");
    assert_eq!(backs.len(), 2);
    assert!(text(&backs[1]).contains("breaks the agreed design"));
    assert!(!text(&backs[1]).contains("only a new head"));
    assert_eq!((requests(&p).len(), asks(&p).len()), (1, 1));
    // Then each is asked for its answer.
    give(&ctx, &said(&p, "ready-3", HEAD, WORDS)).await;
    assert_eq!((requests(&p).len(), asks(&p).len()), (2, 2));
    assert_eq!((all(&p, "note.sendback").len(), waits(&p)), (2, 0));
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn only_an_architects_word_at_this_head_under_its_bar_goes_back() {
    let cases: [(&str, Change); 5] = [
        ("designer", |m| m.env.role = Some("designer".into())),
        ("head", |m| {
            m.env.about.as_mut().unwrap().head = Some(NEXT.into())
        }),
        ("no head", |m| m.env.about.as_mut().unwrap().head = None),
        ("pull request", |m| {
            m.env.about.as_mut().unwrap().pr = Some(41)
        }),
        ("commit", |m| {
            let at = json!([{"rule":"home-path","path":"a.rs"}]);
            m.body["commit_refused"] = json!({"turn":"turn-1","at":at})
        }),
    ];
    let (p, _, ctx, _a) = reviewed().await;
    for (n, (case, change)) in cases.into_iter().enumerate() {
        let mut m = against(&format!("other-{n}"));
        change(&mut m);
        inject(&p, &mut m);
        give(&ctx, &m).await;
        assert!(all(&p, "note.sendback").is_empty(), "{case}");
    }
    // The sign-off that was asked for still counts.
    give(&ctx, &signs(&p, "signed")).await;
    assert_eq!((requests(&p).len(), asked(&p).len()), (1, 1));

    // The head alone names the change.
    let (p, _, ctx, _a) = reviewed().await;
    let mut m = against("head-alone");
    m.env.about.as_mut().unwrap().pr = None;
    inject(&p, &mut m);
    give(&ctx, &m).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);

    // No bar asks for the architect.
    let (p, unit, ctx, _) = setup_route(14, true, false).await;
    upgrade(&p, 20);
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
    give(&ctx, &objects(&p, "objection-1")).await;
    give(&ctx, &answer(&p, &asks(&p)[0], "review", NEON, "clean")).await;
    assert!(all(&p, "note.sendback").is_empty());
    assert_eq!((requests(&p).len(), asked(&p).len()), (0, 1));
}

#[tokio::test]
async fn a_restart_at_any_write_of_a_disputed_objection_asks_once() {
    for (point, after) in [
        ("doc.coordinator.pool", 0),
        ("doc.coordinator.pool", 1),
        ("doc.coordinator.pool", 2),
        ("evt.coordinator.decision", 0),
    ] {
        let (p, _, ctx, _a) = reviewed().await;
        play(&ctx, &objects(&p, "objection-1")).await;
        let again = said(&p, "ready-2", HEAD, WORDS);
        stopped(&p, &ctx, &again, point, after).await;
        play(&ctx, &again).await;
        play(&ctx, &again).await;
        let notes = requests(&p);
        assert_eq!(notes.len(), 2, "{point} {after}");
        assert!(text(&notes[1]).contains("breaks the agreed design"));
        assert_eq!(all(&p, "note.sendback").len(), 1, "{point} {after}");
        assert_eq!(waits(&p), 0, "{point} {after}");
    }
}
