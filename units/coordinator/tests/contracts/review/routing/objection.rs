//! An architect's objection at a head goes back to the author, and a new
//! sign-off request at that head names it (#6103).
use super::super::landing::{
    asked, give, push,
    restored::{kept, remake, unmark},
};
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

/// The lander says that it finds no sign-off that counts, and not why.
fn unsigned(p: &Player) -> Message {
    let mut m = status(0, MAIN);
    m.env.id = "unsigned".into();
    m.body["request"] = json!(asked(p)[0].env.id);
    let lines = m.body["lines"].as_array_mut().unwrap();
    let line = lines.iter_mut().find(|l| l["name"] == "sign-off").unwrap();
    line["status"] = json!("missing");
    inject(p, &mut m);
    m
}

fn at(m: &Message) -> String {
    format!("EVT {}", m.place.seq)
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

#[tokio::test(start_paused = true)]
async fn a_withheld_signoff_escalates_after_the_author_round_limit() {
    let (mut p, unit, ctx, answering) = reviewed().await;
    let file = HostFile::new("architect-round-limit");
    file.set("contract_rounds = 1");
    let d = file.start(service());
    let first = objects(&p, "architect-edits-1");
    assert_eq!(d.handle(&ctx, &first).await, Handled::Done);
    assert_eq!(all(&p, "note.sendback").len(), 1);
    give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
    let notes = requests(&p);
    assert_eq!(notes.len(), 2);
    let mut next = against("architect-edits-2");
    next.env.about = notes[1].env.about.clone();
    next.body["text"] = json!("Fix the boundary case and update the example.");
    inject(&p, &mut next);
    assert_eq!(d.handle(&ctx, &next).await, Handled::Done);
    assert_eq!(all(&p, "note.sendback").len(), 1);
    let shown = all(&p, "note.escalate");
    assert_eq!(shown.len(), 1);
    assert!(text(&shown[0]).contains("1 author round"));
    let mut archives = ctx
        .hub
        .doc_keys("doc.coordinator.objection.")
        .await
        .unwrap();
    assert_eq!(archives.len(), 2);
    let second = archives
        .pop()
        .filter(|key| text(&shown[0]).contains(key.strip_prefix("doc.coordinator.").unwrap()))
        .unwrap_or_else(|| archives.pop().unwrap());
    let key = second.strip_prefix("doc.coordinator.").unwrap();
    let archived = ctx.hub.doc_get(&second).await.unwrap().unwrap();
    assert_eq!(archived.value["text"], next.body["text"]);
    assert!(text(&shown[0]).contains(&format!("nats kv get doc_coordinator {key} --raw")));
    assert!(!text(&shown[0]).contains("nats stream get EVT"));
    assert!(asked(&p).is_empty());
    assert!(answering.findings().is_empty());
    assert!(p.check_published(&unit).is_empty());
}

#[tokio::test(start_paused = true)]
async fn escalation_can_retrieve_an_expired_objection_at_the_minimum_reason_budget() {
    let (mut p, unit, ctx, answering) = reviewed().await;
    let file = HostFile::new("architect-expired-escalation");
    file.set("escalation_bytes = 64");
    let d = file.start(service());
    let mut expired = against("architect-expired");
    expired.place.seq = 1_000_000;
    expired.body["text"] = json!(format!(
        "Needs a human decision. {}",
        "More context. ".repeat(200)
    ));
    assert_eq!(d.handle(&ctx, &expired).await, Handled::Done);
    let notes = all(&p, "note.escalate");
    assert_eq!(notes.len(), 1);
    let note = text(&notes[0]);
    assert!(note.contains("0 author rounds"));
    assert!(note.contains("EVT 1000000"));
    let documents = ctx
        .hub
        .doc_keys("doc.coordinator.objection.")
        .await
        .unwrap();
    assert_eq!(documents.len(), 1);
    let key = documents[0].strip_prefix("doc.coordinator.").unwrap();
    assert!(note.contains(&format!("nats kv get doc_coordinator {key} --raw")));
    assert!(!note.contains("nats stream get EVT"));
    assert!(all(&p, "note.sendback").is_empty());
    assert!(answering.findings().is_empty());
    assert!(p.check_published(&unit).is_empty());
}

#[tokio::test(start_paused = true)]
async fn archived_objections_are_delivered_and_approval_resets_the_count() {
    for expired in [false, true] {
        let (mut p, unit, ctx, answering) = reviewed().await;
        let file = HostFile::new(&format!("architect-round-reset-{expired}"));
        file.set("contract_rounds = 1");
        let d = file.start(service());
        let first = if expired {
            let mut first = against("architect-edits-1");
            first.place.seq = 41;
            first.body["text"] = json!(format!(
                "{WHY}\n{}\nLast archived edit.",
                "More edits.\n".repeat(300)
            ));
            first
        } else {
            objects(&p, "architect-edits-1")
        };
        assert_eq!(d.handle(&ctx, &first).await, Handled::Done);
        let notes = all(&p, "note.sendback");
        assert_eq!(notes.len(), 1);
        assert!(!text(&notes[0]).contains("EVT no longer has"));
        assert_eq!(text(&notes[0]).contains("Last archived edit."), expired);
        if !expired {
            give(&ctx, &signs(&p, "signed")).await;
        }
        upgrade(&p, 49);
        push(&ctx, 50).await;
        let mut opened = pr(56, "opened-with-files", NEXT, Some(12));
        opened.body["files"] = json!(["design/card"]);
        give(&ctx, &opened).await;
        give(&ctx, &pr(57, "read", NEXT, Some(12))).await;
        give(&ctx, &ready(58, NEXT, Some(40))).await;
        upgrade(&p, 58);
        let mut next = against("architect-edits-2");
        next.env.about.as_mut().unwrap().head = Some(NEXT.into());
        inject(&p, &mut next);
        assert_eq!(d.handle(&ctx, &next).await, Handled::Done);
        assert_eq!(all(&p, "note.sendback").len(), if expired { 1 } else { 2 });
        let escalations = all(&p, "note.escalate");
        assert_eq!(escalations.len(), usize::from(expired));
        if let Some(note) = escalations.first() {
            assert!(text(note).contains("1 author round"));
        }
        assert!(answering.findings().is_empty());
        assert!(p.check_published(&unit).is_empty());
    }
}

#[tokio::test]
async fn disputing_an_objection_keeps_the_review_that_is_out() {
    for reorder in [false, true] {
        let (mut p, unit, ctx, _) = setup_route(14, true, true).await;
        upgrade(&p, 20);
        let _a = p.answer_requests(&unit).await;
        give(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
        let notes = asks(&p);
        assert_eq!(notes.len(), 1);
        let original = &notes[0];

        give(&ctx, &objects(&p, "objection-1")).await;
        assert_eq!(all(&p, "note.sendback").len(), 1);
        revise(&p, "rules", "doc.rules.rules", |r| {
            if reorder {
                r["review"]["rule"][0]["path"]
                    .as_array_mut()
                    .unwrap()
                    .swap(0, 1);
            }
        })
        .await;
        let mut rules = changed(0);
        rules.env.id = "rules-refreshed".into();
        inject(&p, &mut rules);
        give(&ctx, &rules).await;
        assert_eq!(asks(&p).len(), 1);
        give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
        assert_eq!(
            (asks(&p).len(), requests(&p).len()),
            (1, 2),
            "reorder={reorder}"
        );

        give(&ctx, &signs(&p, "signed")).await;
        assert!(asked(&p).is_empty());
        give(&ctx, &answer(&p, original, "review-1", NEON, "clean")).await;
        assert_eq!((asks(&p).len(), asked(&p).len()), (1, 1));
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_dispute_replaces_a_review_the_new_policy_cannot_use() {
    let (mut p, unit, ctx, _) = setup_route(14, true, true).await;
    upgrade(&p, 20);
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
    assert_eq!(asks(&p).len(), 1);
    give(&ctx, &objects(&p, "objection-1")).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);

    revise(&p, "rules", "doc.rules.rules", |r| {
        r["review"]["rule"][0]["path"]
            .as_array_mut()
            .unwrap()
            .remove(0);
    })
    .await;
    let mut rules = changed(0);
    rules.env.id = "rules-require-sol".into();
    inject(&p, &mut rules);
    give(&ctx, &rules).await;
    assert_eq!(asks(&p).len(), 1);

    give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
    assert_eq!(asks(&p).len(), 2);
    assert_eq!(decisions(&p, "review")[1].body["binding"]["model"], SOL);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_new_head_replaces_the_review_kept_during_an_objection() {
    let (mut p, unit, ctx, _) = setup_route(14, true, true).await;
    upgrade(&p, 20);
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
    let notes = asks(&p);
    assert_eq!(notes.len(), 1);
    give(&ctx, &objects(&p, "objection-1")).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);

    push(&ctx, 50).await;
    let notes = asks(&p);
    assert_eq!(notes.len(), 2);
    assert_eq!(
        notes[1].env.about.as_ref().unwrap().head.as_deref(),
        Some(NEXT)
    );
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn findings_end_the_review_kept_during_an_objection() {
    let (mut p, unit, ctx, _) = setup_route(14, true, true).await;
    upgrade(&p, 20);
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
    let notes = asks(&p);
    assert_eq!(notes.len(), 1);
    let objection = objects(&p, "objection-1");
    give(&ctx, &objection).await;
    remade(&p, objection.place.seq);
    give(&ctx, &answer(&p, &notes[0], "finding", NEON, "findings")).await;
    assert_eq!(asks(&p).len(), 1);

    give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
    let backs = all(&p, "note.sendback");
    assert_eq!((backs.len(), asks(&p).len()), (2, 1));
    assert!(text(&backs[1]).contains("review findings"));

    give(&ctx, &said(&p, "ready-3", HEAD, WORDS)).await;
    assert_eq!(asks(&p).len(), 2);
    assert!(asked(&p).is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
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
    give(&ctx, &unsigned(&p)).await;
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

    let backs = all(&p, "note.sendback");
    assert_eq!(backs.len(), 2);
    assert!(text(&backs[1]).contains("breaks the agreed design"));
    assert!(!text(&backs[1]).contains("only a new head"));
    assert_eq!((requests(&p).len(), asks(&p).len()), (1, 1));
    give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
    assert_eq!((requests(&p).len(), asks(&p).len()), (2, 2));
    assert_eq!((all(&p, "note.sendback").len(), waits(&p)), (2, 0));
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_newer_objection_is_told_before_it_is_disputed() {
    let (mut p, unit, ctx, _a) = reviewed().await;
    give(&ctx, &objects(&p, "objection-1")).await;
    let newer = objects(&p, "objection-2");
    give(&ctx, &newer).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);
    give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
    let backs = all(&p, "note.sendback");
    assert_eq!((backs.len(), requests(&p).len()), (2, 1));
    assert!(text(&backs[1]).contains(&at(&newer)));
    assert!(!text(&backs[1]).contains("only a new head"));
    // The head still has its one dispute.
    give(&ctx, &said(&p, "ready-3", HEAD, WORDS)).await;
    let notes = requests(&p);
    assert_eq!((notes.len(), waits(&p)), (2, 0));
    assert!(text(&notes[1]).contains(&at(&newer)));
    assert_eq!(all(&p, "note.sendback").len(), 2);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn an_objection_that_a_signoff_answered_leaves_nothing_to_dispute() {
    let (mut p, unit, ctx, _a) = reviewed().await;
    give(&ctx, &objects(&p, "objection-1")).await;
    give(&ctx, &signs(&p, "signed")).await;
    assert!(asked(&p).is_empty());
    give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
    assert_eq!((requests(&p).len(), asked(&p).len()), (1, 1));
    assert_eq!((all(&p, "note.sendback").len(), waits(&p)), (1, 0));
    assert_eq!(p.check_published(&unit), Vec::<String>::new());

    // A second objection, signed away, does not keep a reviewer's findings from
    // their own dispute.
    let (p, unit, ctx, _) = setup_route(14, true, true).await;
    upgrade(&p, 20);
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
    give(&ctx, &objects(&p, "objection-1")).await;
    give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
    give(&ctx, &objects(&p, "objection-2")).await;
    give(&ctx, &signs(&p, "signed")).await;
    let reviews = asks(&p);
    let finding = answer(&p, reviews.last().unwrap(), "finding", NEON, "findings");
    give(&ctx, &finding).await;
    assert_eq!(all(&p, "note.sendback").len(), 2);
    give(&ctx, &said(&p, "ready-3", HEAD, WORDS)).await;
    let notes = asks(&p);
    assert_eq!((notes.len(), waits(&p)), (reviews.len() + 1, 0));
    let stamp = &notes.last().unwrap().body["review"];
    assert_eq!(stamp["findings"][0]["seq"], finding.place.seq);
}

#[tokio::test]
async fn a_signoff_that_the_lander_refuses_leaves_the_objection_in_the_next_request() {
    let (mut p, unit, ctx, _a) = reviewed().await;
    let objection = objects(&p, "objection-1");
    give(&ctx, &objection).await;
    give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
    give(&ctx, &signs(&p, "signed")).await;
    assert_eq!((requests(&p).len(), asked(&p).len()), (2, 1));
    let refused = unsigned(&p);
    give(&ctx, &refused).await;
    give(&ctx, &refused).await;
    let notes = requests(&p);
    assert_eq!(notes.len(), 3);
    for part in [at(&objection), at(&refused), "sign again".into()] {
        assert!(text(&notes[2]).contains(&part), "{part}");
    }
    give(&ctx, &signs(&p, "signed-again")).await;
    assert_eq!(requests(&p).len(), 3);
    assert_eq!(all(&p, "note.sendback").len(), 1);
    assert!(decisions(&p, "escalate").is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn an_objection_that_names_the_pull_request_alone_finds_its_task() {
    let (p, _, ctx, _a) = reviewed().await;
    let mut m = against("no-issue");
    m.env.about.as_mut().unwrap().issue = None;
    inject(&p, &mut m);
    give(&ctx, &m).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);

    // It came before anything proved whose the pull request is.
    let mut w = writer(3);
    w.body["family"] = json!("gpt");
    let (p, unit, ctx) = setup_unopened(14, true, None, Some(w)).await;
    let _a = p.answer_requests(&unit).await;
    let mut m = against("early");
    m.env.about.as_mut().unwrap().issue = None;
    m.place = Place::new("EVT", 4);
    give(&ctx, &m).await;
    let mut opened = pr(5, "opened-with-files", HEAD, Some(12));
    opened.body["files"] = json!(["design/card"]);
    give(&ctx, &opened).await;
    give(&ctx, &pr(6, "read", HEAD, Some(12))).await;
    give(&ctx, &ready(7, HEAD, Some(40))).await;
    let backs = all(&p, "note.sendback");
    assert_eq!(backs.len(), 1);
    assert!(text(&backs[0]).contains("breaks the agreed design"));
    assert!(requests(&p).is_empty());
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

#[tokio::test]
async fn long_findings_leave_room_for_the_objection_that_a_ready_disputes() {
    let long = format!("{WHY}\n{}", "More of the objection.\n".repeat(400));
    // More blanks before the reason than a quote has room for.
    let late = format!("{}{WHY}", " \n".repeat(10_000));
    for (name, why) in [
        ("short", WHY),
        ("long", long.as_str()),
        ("late", late.as_str()),
    ] {
        let file = HostFile::new(&format!("objection-{name}"));
        file.set("sendback_note_bytes = 4096");
        let (p, unit, ctx, _) = setup_route(14, true, true).await;
        upgrade(&p, 20);
        let _a = p.answer_requests(&unit).await;
        let d = file.start(service());
        let play = async |m: &Message| assert_eq!(d.handle(&ctx, m).await, Handled::Done);
        play(&said(&p, "ready-1", HEAD, "Ready")).await;
        // The first sign-off request goes out beside the review.
        assert_eq!((asks(&p).len(), requests(&p).len()), (1, 1), "{name}");
        let mut finding = receipt(&asks(&p)[0], 0, NEON, "findings");
        finding.env.id = "finding-1".into();
        finding.body["evidence"] = json!("`src/b.rs:1` is wrong.\n".repeat(400));
        inject(&p, &mut finding);
        // The finding is kept, but its send-back is not: both go in one note.
        let cut = file.start(service());
        stopped_by(cut, &p, &ctx, &finding, "doc.coordinator.pool", 1).await;
        assert!(all(&p, "note.sendback").is_empty());
        let mut objection = against("objection-1");
        objection.body["text"] = json!(why);
        inject(&p, &mut objection);
        play(&objection).await;
        play(&finding).await;

        let (_, note) = sent_back(&p, ["note", "decision"]);
        if name == "long" {
            assert_eq!(text(&note).matches("More of the objection.").count(), 400);
        } else {
            assert!(note.body["text"].to_string().len() <= 4096 + 2);
        }
        for part in [
            "review findings, an architect's objection",
            at(&objection).as_str(),
            "\n> `src/a.rs:3` breaks the agreed design.",
            at(&finding).as_str(),
            "\n> `src/b.rs:1` is wrong.",
        ] {
            assert!(text(&note).contains(part), "{name} {part}: {}", text(&note));
        }

        // One Ready disputes both, since the author was told of both.
        play(&said(&p, "ready-2", HEAD, WORDS)).await;
        let notes = asks(&p);
        assert_eq!(notes.len(), 2, "{name}");
        give(&ctx, &answer(&p, &notes[1], "review-2", NEON, "clean")).await;
        let signoffs = requests(&p);
        assert_eq!(signoffs.len(), 2, "{name}");
        assert!(!text(&signoffs[0]).contains(&at(&objection)), "{name}");
        for part in [at(&objection).as_str(), "breaks the agreed design"] {
            assert!(text(&signoffs[1]).contains(part), "{name} {part}");
        }
        assert_eq!(all(&p, "note.sendback").len(), 1, "{name}");
    }
}

#[tokio::test]
async fn an_objection_with_no_text_is_not_disputed_and_waits_for_a_new_head_or_a_signoff() {
    for (name, why) in [("blank", " \n\t "), ("hidden", "\u{200b}")] {
        let (mut p, unit, ctx, _a) = reviewed().await;
        let mut objection = against("objection-1");
        objection.body["text"] = json!(why);
        inject(&p, &mut objection);
        give(&ctx, &objection).await;
        let (_, note) = sent_back(&p, ["note", "decision"]);
        for part in [at(&objection).as_str(), "It has no text to show"] {
            assert!(text(&note).contains(part), "{name} {part}: {}", text(&note));
        }
        give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
        assert_eq!((requests(&p).len(), waits(&p)), (1, 1), "{name}");
        assert_eq!(all(&p, "note.sendback").len(), 1, "{name}");
        assert!(asked(&p).is_empty(), "{name}");
        // Once it is signed away, the next Ready ends the send-back.
        give(&ctx, &signs(&p, "signed")).await;
        give(&ctx, &said(&p, "ready-3", HEAD, WORDS)).await;
        assert_eq!((requests(&p).len(), waits(&p)), (1, 1), "{name}");
        assert_eq!(asked(&p).len(), 1, "{name}");
        assert_eq!(all(&p, "note.sendback").len(), 1, "{name}");
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn an_objection_with_no_text_leaves_the_reviewer_its_answer_to_a_dispute() {
    let none = "It has no text to show";
    // Both in one send-back, or the objection after the findings went back.
    for together in [true, false] {
        let (mut p, unit, ctx, _) = setup_route(14, true, true).await;
        upgrade(&p, 20);
        let _a = p.answer_requests(&unit).await;
        play(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
        let mut finding = receipt(&asks(&p)[0], 0, NEON, "findings");
        finding.env.id = "finding-1".into();
        finding.body["evidence"] = json!("    let a = 1;\n    let b = 2;\nis wrong.");
        inject(&p, &mut finding);
        if together {
            stopped(&p, &ctx, &finding, "doc.coordinator.pool", 1).await;
        } else {
            play(&ctx, &finding).await;
        }
        let mut objection = against("objection-1");
        objection.body["text"] = json!(" \n ");
        inject(&p, &mut objection);
        play(&ctx, &objection).await;
        play(&ctx, &finding).await;
        let (_, note) = sent_back(&p, ["note", "decision"]);
        assert_eq!(text(&note).contains(none), together);
        // The first line of a finding keeps its indentation.
        assert!(text(&note).contains("\n>     let a = 1;\n>     let b = 2;\n"));

        // The Ready disputes the finding, and its reviewer is asked at once.
        play(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
        let notes = asks(&p);
        assert_eq!((notes.len(), waits(&p)), (2, 0), "{together}");
        assert_eq!(all(&p, "note.sendback").len(), 1, "{together}");
        give(&ctx, &answer(&p, &notes[1], "review-2", NEON, "clean")).await;

        // The objection still stands, and is now all that holds the change.
        let backs = all(&p, "note.sendback");
        assert_eq!(backs.len(), 2, "{together}");
        assert!(text(&backs[1]).contains(none), "{together}");
        assert!(!text(&backs[1]).contains("review findings"), "{together}");
        give(&ctx, &said(&p, "ready-3", HEAD, WORDS)).await;
        assert_eq!((asks(&p).len(), waits(&p)), (2, 1), "{together}");
        assert_eq!((requests(&p).len(), asked(&p).len()), (1, 0), "{together}");
        give(&ctx, &signs(&p, "signed")).await;
        give(&ctx, &said(&p, "ready-4", HEAD, WORDS)).await;
        assert_eq!((requests(&p).len(), asked(&p).len()), (1, 1), "{together}");
        assert_eq!(all(&p, "note.sendback").len(), 2, "{together}");
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn an_old_signoff_does_not_answer_an_objection_after_evt_is_remade() {
    let (mut p, unit, ctx, _a) = reviewed().await;
    give(&ctx, &arch(81, HEAD)).await;
    assert_eq!(asked(&p).len(), 1);
    p.clock.advance(chrono::Duration::seconds(1));
    p.hub.remake_stream("EVT");
    // Its place is below that of the signoff.
    let mut objection = against("objection-1");
    objection.place.seq = 40;
    give(&ctx, &objection).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);
    assert_eq!(requests(&p).len(), 1);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn an_objection_for_another_task_under_an_old_id_does_not_date_the_unmarked_one() {
    for issue in [12, 13] {
        let (mut p, unit, ctx, _a) = reviewed().await;
        let mut objection = against("objection-1");
        objection.env.about.as_mut().unwrap().pr = None;
        objection.place.seq = 81;
        give(&ctx, &objection).await;
        assert_eq!(all(&p, "note.sendback").len(), 1);
        // An earlier version did not save its EVT.
        revise(&p, "coordinator", "doc.coordinator.pool", |v| {
            let said = &mut v["row"]["proofs"]["withheld"]["objection-1"];
            assert!(said.as_object_mut().unwrap().remove("origin").is_some());
        })
        .await;
        p.clock.advance(chrono::Duration::seconds(1));
        p.hub.remake_stream("EVT");
        upgrade(&p, 79);
        objection.env.about.as_mut().unwrap().issue = Some(issue);
        inject(&p, &mut objection);
        assert_eq!(objection.place.seq, 81);
        give(&ctx, &arch(40, HEAD)).await;
        // The signoff answers the objection only if that is of an earlier EVT.
        let pool = p
            .connect("coordinator")
            .doc_get("doc.coordinator.pool")
            .await;
        let row = pool.unwrap().unwrap().value["row"].clone();
        let origin = &row["proofs"]["withheld"]["objection-1"]["origin"];
        assert!(origin.is_object());
        assert_eq!(origin["created"].is_string(), issue == 12, "{issue}");
        give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
        assert_eq!(asked(&p).len(), usize::from(issue == 13), "{issue}");
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// EVT is made again, and its next event gets this place.
fn remade(p: &Player, next: u64) {
    remake(p);
    upgrade(p, next - 2);
}

#[tokio::test]
async fn another_objection_at_the_place_of_the_one_sent_is_told_before_it_is_disputed() {
    for marked in [true, false] {
        let (mut p, unit, ctx, _a) = reviewed().await;
        let old = objects(&p, "objection-1");
        give(&ctx, &old).await;
        assert_eq!(all(&p, "note.sendback").len(), 1);
        if !marked {
            unmark(&ctx).await;
        }
        remade(&p, old.place.seq);
        let mut other = against("objection-2");
        other.body["text"] = json!("[claude] (arch) Withheld.\n`src/b.rs:9` has no owner.");
        inject(&p, &mut other);
        assert_eq!(other.place.seq, old.place.seq);
        give(&ctx, &other).await;
        // The author disputes the first one, and gets the other.
        give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
        let backs = all(&p, "note.sendback");
        assert_eq!((backs.len(), requests(&p).len()), (2, 1), "{marked}");
        assert!(text(&backs[1]).contains("`src/b.rs:9` has no owner"));
        assert!(!text(&backs[1]).contains("only a new head"), "{marked}");
        give(&ctx, &said(&p, "ready-3", HEAD, WORDS)).await;
        let notes = requests(&p);
        assert_eq!((notes.len(), waits(&p)), (2, 0), "{marked}");
        assert!(text(&notes[1]).contains("`src/b.rs:9` has no owner"));
        assert_eq!(all(&p, "note.sendback").len(), 2, "{marked}");
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn another_objection_at_the_place_of_a_disputed_one_goes_back() {
    for marked in [true, false] {
        let (mut p, unit, ctx, _a) = reviewed().await;
        let old = objects(&p, "objection-1");
        give(&ctx, &old).await;
        give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
        assert_eq!((all(&p, "note.sendback").len(), requests(&p).len()), (1, 2));
        if !marked {
            unmark(&ctx).await;
        }
        remade(&p, old.place.seq);
        let other = objects(&p, "objection-2");
        assert_eq!(other.place.seq, old.place.seq);
        give(&ctx, &other).await;
        give(&ctx, &other).await;
        let backs = all(&p, "note.sendback");
        assert_eq!((backs.len(), requests(&p).len()), (2, 2), "{marked}");
        assert!(text(&backs[1]).contains("only a new head enters review again"));
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_ready_of_an_earlier_evt_disputes_no_objection_of_todays() {
    let (mut p, unit, ctx, _a) = reviewed().await;
    upgrade(&p, 90);
    let old = kept(&p, said(&p, "ready-old", HEAD, WORDS));
    remade(&p, 53);
    let objection = objects(&p, "objection-1");
    assert!(objection.place.seq < old.place.seq);
    give(&ctx, &objection).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);
    give(&ctx, &old).await;
    assert_eq!((requests(&p).len(), waits(&p)), (1, 1));
    give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
    assert_eq!((requests(&p).len(), waits(&p)), (2, 1));
    assert_eq!(all(&p, "note.sendback").len(), 1);
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_finding_at_the_place_of_the_objection_sent_is_told_before_it_is_disputed() {
    // A Ready of today's EVT brings the note that tells it, or one of the EVT before.
    for restored in [false, true] {
        let (mut p, unit, ctx, _) = setup_route(14, true, true).await;
        upgrade(&p, 20);
        let _a = p.answer_requests(&unit).await;
        give(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
        let objection = objects(&p, "objection-1");
        give(&ctx, &objection).await;
        assert_eq!(all(&p, "note.sendback").len(), 1);
        let old = kept(&p, said(&p, "ready-old", HEAD, WORDS));
        remade(&p, objection.place.seq);
        let finding = answer(&p, &asks(&p)[0], "finding", NEON, "findings");
        assert_eq!(finding.place.seq, objection.place.seq);
        give(&ctx, &finding).await;
        assert_eq!(all(&p, "note.sendback").len(), 1);
        let first = if restored {
            old
        } else {
            said(&p, "ready-2", HEAD, WORDS)
        };
        give(&ctx, &first).await;
        let backs = all(&p, "note.sendback");
        assert_eq!(backs.len(), 2, "{restored}");
        for part in ["finding: `src/a.rs:3`", "breaks the agreed design"] {
            assert!(text(&backs[1]).contains(part), "{restored} {part}");
        }
        assert!(!text(&backs[1]).contains("only a new head"), "{restored}");
        assert_eq!((requests(&p).len(), asks(&p).len()), (1, 1), "{restored}");
        // The author has both now, so the next Ready disputes both.
        give(&ctx, &said(&p, "ready-3", HEAD, WORDS)).await;
        assert_eq!((requests(&p).len(), asks(&p).len()), (2, 2), "{restored}");
        let told = (all(&p, "note.sendback").len(), waits(&p));
        assert_eq!(told, (2, 0), "{restored}");
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_finding_restored_from_an_evt_that_has_gone_is_told_before_it_is_disputed() {
    for marked in [true, false] {
        let (mut p, unit, ctx, _) = setup_route(14, true, true).await;
        upgrade(&p, 20);
        let _a = p.answer_requests(&unit).await;
        give(&ctx, &said(&p, "ready-1", HEAD, "Ready")).await;
        give(&ctx, &objects(&p, "objection-1")).await;
        if !marked {
            unmark(&ctx).await;
        }
        // It comes in the next EVT, which goes before anybody has read it.
        remade(&p, 30);
        let finding = kept(&p, answer(&p, &asks(&p)[0], "finding", NEON, "findings"));
        remade(&p, 30);
        give(&ctx, &finding).await;
        give(&ctx, &said(&p, "ready-2", HEAD, WORDS)).await;
        let backs = all(&p, "note.sendback");
        assert_eq!((backs.len(), asks(&p).len()), (2, 1), "{marked}");
        assert!(text(&backs[1]).contains("finding: `src/a.rs:3`"));
        give(&ctx, &said(&p, "ready-3", HEAD, WORDS)).await;
        assert_eq!((requests(&p).len(), asks(&p).len()), (2, 2), "{marked}");
        assert_eq!(all(&p, "note.sendback").len(), 2, "{marked}");
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}
