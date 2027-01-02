//! The designer's read of a contract change comes before its last review
//! (#2693). The bridge, the designer and the reviewers are played.
use super::landing::asked;
use super::*;

/// A repository with units, whose contracts have a gate.
fn landing() -> Value {
    let row = json!({"verdicts":["linux-x86_64"]});
    let gate = json!({"review_receipt":true,"tier3_paths":[],"units":{"contracts":row,"tree":row,"release":row}});
    json!({"github":{"gate":{"demo":gate}},"landing":{"overriders":[]}})
}
pub(super) fn reads() -> Dispatch {
    Dispatch {
        landing: serde_json::from_value(landing()).unwrap(),
        ..played(false)
    }
}
async fn give(ctx: &Ctx, m: &Message) {
    let done = reads().handle(ctx, m).await;
    assert_eq!(done, Handled::Done, "{} {}", m.env.kind, m.place.seq);
}

fn designer() -> Seat {
    Seat::Topic {
        name: "designer".into(),
        repo: "demo".into(),
        issue: 12,
    }
}

async fn seat_designer(p: &Player) {
    revise(p, "rules", "doc.rules.rules", |r| {
        let seat = json!({"name":"designer","role":"designer","account":"claude-a","model":"claude-opus-5-5"});
        r["seat"].as_array_mut().unwrap().push(seat);
    })
    .await;
}

/// A change of these files, and its Ready. Day 19 has two stages, day 14 one.
async fn change(day: u8, files: Value) -> (Player, UnitToml, Ctx, Message) {
    let mut w = writer(3);
    w.body["family"] = json!("gpt");
    let (p, unit, ctx) = setup_unopened(day, true, Some(MAIN), Some(w)).await;
    seat_designer(&p).await;
    let mut opened = pr(5, "opened-with-files", HEAD, Some(12));
    opened.body["files"] = files;
    give(&ctx, &opened).await;
    give(&ctx, &pr(6, "read", HEAD, Some(12))).await;
    (p, unit, ctx, ready(7, HEAD, Some(40)))
}
pub(super) async fn contract(day: u8) -> (Player, UnitToml, Ctx, Message) {
    change(day, json!(["contracts/demo/a.json"])).await
}

/// A turn in which the designer wrote part of the change.
fn designers_turn(seq: u64) -> Message {
    let mut turn = writer(seq);
    turn.body["id"] = json!("20261221T010000Z-designer");
    turn.body["start_head"] = json!(HEAD);
    turn.body["family"] = json!("gpt");
    turn.body["seat"] = json!(designer());
    turn.body["role"] = json!("designer");
    turn
}

fn requests(p: &Player) -> Vec<Message> {
    all(p, "note.assign")
}

/// The `about` that the text of the note asks for, and nothing beside it.
fn about_asked(note: &Message) -> Value {
    let text = note.body["text"].as_str().unwrap();
    let mut about = json!({});
    for line in text.lines().filter_map(|l| l.strip_prefix("- ")) {
        let (key, value) = line.split_once(": ").unwrap();
        about[key] = match key {
            "issue" | "pr" => json!(value.parse::<u64>().unwrap()),
            _ => json!(value),
        };
    }
    about
}

/// The designer's done for this request, or its objection, by the note's text.
fn word(note: &Message, seq: u64, objects: bool) -> Message {
    let mut m = event("roles/evt.roles.done.v2.examples/ok/triaged", seq);
    if objects {
        m.env.kind = "evt.roles.blocked".into();
        m.env.v = 1;
        m.body["text"] = json!("the field has two meanings");
    }
    m.env.about = Some(serde_json::from_value(about_asked(note)).unwrap());
    m.env.seat = None;
    m.env.seat_parts = Some(note.env.recipient().unwrap().into());
    m.env.role = Some("designer".into());
    m
}

/// The end of the turn that took this request in.
fn ended(note: &Message, seq: u64) -> Message {
    let mut m = event(
        "bridge/evt.bridge.turn.v2.examples/ok/ended-escalate-by-topic",
        seq,
    );
    m.body["id"] = json!(format!("20261219T113010Z-host-a-designer-demo-12-1-{seq}"));
    m.body["seat"] = json!(note.env.recipient().unwrap());
    m.body["role"] = json!("designer");
    m.body["notes"] = json!([{"id":note.env.id}]);
    m
}

async fn hold_label(p: &Player, ctx: &Ctx, seq: u64, held: bool) {
    let mut m = event("forge/evt.forge.issue.v1.examples/ok/labelled", seq);
    m.env.id = format!("hold-{seq}");
    m.env.about.as_mut().unwrap().repo = Some("demo".into());
    m.body["number"] = json!(12);
    let names = m.body["names"].as_array_mut().unwrap();
    names.retain(|name| name != "hold");
    if held {
        names.push(json!("hold"));
    }
    fold(p, &m).await;
    give(ctx, &m).await;
}

fn keeps_contracts(p: &mut Player, unit: &UnitToml) {
    assert_eq!(p.check_published(unit), Vec::<String>::new());
}

/// Why the last review or the landing does not go on.
fn reasons(p: &Player, rule: &str) -> Vec<String> {
    let mut said = decisions(p, "escalate");
    said.retain(|m| m.body["rule"] == rule);
    said.iter()
        .map(|m| m.body["reason"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn fold_live_keeps_initial_limits_across_refresh() {
    // Each kind of evidence arrives once during the refresh and once after it.
    for review_first in [true, false] {
        let file = Arc::new(HostFile::new(&format!("fold-limits-{review_first}")));
        file.set("round_evidence_bytes = 900\nescalation_bytes = 900");
        let (p, unit, ctx, m) = contract(19).await;
        let answering = p.answer_requests(&unit).await;
        let d = Arc::new(file.start(reads()));
        assert_eq!(d.handle(&ctx, &m).await, Handled::Done);

        let (review_at, edits_at) = if review_first { (41, 42) } else { (42, 41) };
        let mut review = receipt(&asks(&p)[0], review_at, NEON, "clean");
        review.body["evidence"] = json!("x".repeat(500));
        let mut edits = word(&requests(&p)[0], edits_at, true);
        edits.body["text"] = json!("y".repeat(500));
        let (first, next) = if review_first {
            (&review, &edits)
        } else {
            (&edits, &review)
        };
        let live = d.clone();
        let host = file.clone();
        let loading = during(
            &ctx,
            |key, value| key == POOL && value.is_null(),
            Box::pin(async move {
                host.set("round_evidence_bytes = 64\nescalation_bytes = 64");
                live.tuning.refresh();
            }),
        );
        assert_eq!(d.handle(&loading, first).await, Handled::Done);
        assert_eq!(d.tuning.get().round_evidence_bytes, 64);
        assert_eq!(d.handle(&ctx, next).await, Handled::Done);

        let row = row::saved(&ctx).await;
        let evidence = &row["proofs"]["seen"][review.env.id.as_str()]["evidence"];
        let objection = &row["routing"]["read"]["objection"]["text"];
        let lengths = (
            evidence.as_str().unwrap().len(),
            objection.as_str().unwrap().len(),
        );
        assert_eq!(lengths, if review_first { (500, 64) } else { (64, 500) });
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn one_request_goes_out_and_the_last_review_follows_the_read() {
    for order in ["read-first", "review-first", "end-before-done"] {
        let (mut p, unit, ctx, m) = contract(19).await;
        let answering = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        let (notes, said) = (requests(&p), decisions(&p, "forward"));
        assert_eq!((notes.len(), said.len()), (1, 1));
        let (note, decision) = (&notes[0], &said[0]);
        assert_eq!(note.env.recipient(), Some(designer()));
        let about = note.env.about.as_ref().unwrap();
        assert_eq!(about.step.as_ref(), Some(&decision.env.id));
        for about in [about, decision.env.about.as_ref().unwrap()] {
            assert_eq!((about.issue, about.pr), (Some(12), Some(40)));
            assert_eq!(about.head.as_deref(), Some(HEAD));
        }
        assert_eq!(decision.body["rule"], "contract-read");
        assert_eq!(decision.body["state"], "applied");
        assert_eq!(decision.body["to"], "designer");
        assert_eq!(decision.body["note"]["seq"], note.place.seq);
        assert_eq!(decision.body["note"]["id"], json!(note.env.id));
        let text = note.body["text"].as_str().unwrap();
        for part in [HEAD, "pr: 40", "issue: 12", &decision.env.id, &note.env.id] {
            assert!(text.contains(part), "{text}");
        }
        assert!(text.contains("step and ask above"), "{text}");
        // All that the lander compares of a done's `about` (units/lander/README.md,
        // "The designer's read"). That this unit takes it too is seen below.
        assert_eq!(
            about_asked(note),
            json!({"repo":"demo","issue":12,"pr":40,"head":HEAD,
                "step":decision.env.id,"ask":decision.body["note"]["id"]})
        );
        // The first of two stages does not wait.
        assert_eq!(asks(&p).len(), 1);

        let first = receipt(&asks(&p)[0], 41, NEON, "clean");
        let (done, end) = (word(note, 42, false), ended(note, 43));
        let steps = match order {
            "read-first" => [&done, &end, &first],
            "review-first" => [&first, &done, &end],
            _ => [&first, &end, &done],
        };
        for step in &steps[..2] {
            give(&ctx, step).await;
            give(&ctx, step).await;
            assert_eq!(asks(&p).len(), 1, "{order}");
        }
        give(&ctx, steps[2]).await;
        assert_eq!(asks(&p).len(), 2, "{order}");
        assert_eq!(decisions(&p, "review")[1].body["binding"]["model"], CARBON);
        assert!(asked(&p).is_empty());
        for again in [&m, &first, &done, &end, &changed(44)] {
            give(&ctx, again).await;
        }
        assert_eq!(asks(&p).len(), 2);
        give(&ctx, &receipt(&asks(&p)[1], 53, CARBON, "clean")).await;
        assert_eq!(asked(&p).len(), 1);
        assert_eq!((requests(&p).len(), asks(&p).len()), (1, 2));
        assert_eq!(decisions(&p, "forward").len(), 1);
        // The two reviewers are bound, and nobody for the read.
        assert_eq!(all(&p, "req.bridge.bind").len(), 2);
        let shown = usize::from(order == "end-before-done");
        assert_eq!(decisions(&p, "escalate").len(), shown, "{order}");
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

/// Small findings repeat no review of other changes (landing_mended.rs).
#[tokio::test]
async fn a_contract_change_is_read_again_after_small_findings() {
    let (mut p, unit, ctx, _) = contract(14).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["review"]["rule"][0]["path"][0]["stage"][0]["main"] = json!("any");
        r["review"]["repeat_after"] = json!([]);
    })
    .await;
    let answering = p.answer_requests(&unit).await;
    let mut label = event("forge/evt.forge.issue.v1.examples/ok/labelled", 7);
    label.env.about.as_mut().unwrap().repo = Some("demo".into());
    label.body["number"] = json!(12);
    label.body["names"][2] = json!("risk:ordinary");
    fold(&p, &label).await;
    give(&ctx, &label).await;
    let first = ready(8, HEAD, Some(40));
    give(&ctx, &first).await;
    let note = requests(&p).remove(0);
    give(&ctx, &word(&note, 41, false)).await;
    give(&ctx, &ended(&note, 42)).await;
    assert_eq!(asks(&p).len(), 1);
    let mut finding = receipt(&asks(&p)[0], 43, NEON, "findings");
    finding.body["worst"] = json!("P3");
    upgrade(&p, 41);
    inject(&p, &mut finding);
    give(&ctx, &finding).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);

    pushed(&ctx, 50).await;
    let notes = requests(&p);
    assert_eq!((notes.len(), asks(&p).len()), (2, 1));
    give(&ctx, &word(&notes[1], 61, false)).await;
    give(&ctx, &ended(&notes[1], 62)).await;
    assert_eq!((asks(&p).len(), asked(&p).len()), (2, 0));
    let about = asks(&p)[1].env.about.clone().unwrap();
    assert_eq!(about.head.as_deref(), Some(NEXT));
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

/// The designer's word is at 60 of an EVT that has gone since.
/// The first review is clean, and the designer was done or objected at 60 of an EVT
/// that has gone since. Gives the request that the designer has.
async fn spoke_before(objects: bool, marked: bool) -> (Player, Ctx, Answering, Message) {
    use super::landing::restored::{remake, unmark};
    let (p, unit, ctx, m) = contract(19).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    give(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
    let note = requests(&p).remove(0);
    let mut old = word(&note, 60, objects);
    old.env.id = "word-1".into();
    give(&ctx, &old).await;
    if !marked {
        unmark(&ctx).await;
    }
    remake(&p);
    (p, ctx, answering, note)
}

#[tokio::test]
async fn what_the_designer_says_is_put_in_order_across_a_remade_evt() {
    for (objects, place, marked) in [
        (false, 20, true),
        (false, 20, false),
        (false, 60, true),
        (true, 20, true),
        (true, 60, true),
        (true, 60, false),
    ] {
        let (p, ctx, answering, note) = spoke_before(objects, marked).await;
        if objects {
            // A later done of the same turn lifts what it said.
            let mut done = word(&note, place, false);
            done.env.id = "word-2".into();
            give(&ctx, &done).await;
        }
        assert_eq!(asks(&p).len(), 1, "{objects} {place} {marked}");
        let mut end = ended(&note, place + 1);
        end.env.id = "designer-ended".into();
        for _ in 0..2 {
            give(&ctx, &end).await;
            assert_eq!(asks(&p).len(), 2, "{objects} {place} {marked}");
        }
        assert!(all(&p, "note.sendback").is_empty());
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn an_objection_of_a_later_evt_stands_against_an_older_done() {
    for (place, marked) in [(20, true), (20, false), (60, true), (60, false)] {
        let (p, ctx, answering, note) = spoke_before(false, marked).await;
        let mut objection = word(&note, place, true);
        objection.env.id = "word-2".into();
        give(&ctx, &objection).await;
        // One of the same EVT that comes late does not lift it.
        let mut late = word(&note, place - 1, false);
        late.env.id = "word-3".into();
        give(&ctx, &late).await;
        let mut end = ended(&note, place + 1);
        end.env.id = "designer-ended".into();
        for _ in 0..2 {
            give(&ctx, &end).await;
            assert_eq!(asks(&p).len(), 1, "{place} {marked}");
            assert_eq!(all(&p, "note.sendback").len(), 1, "{place} {marked}");
        }
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_single_stage_waits_for_the_read() {
    let (mut p, unit, ctx, m) = contract(14).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let note = requests(&p).remove(0);
    give(&ctx, &word(&note, 41, false)).await;
    assert!(asks(&p).is_empty() && decisions(&p, "escalate").is_empty());
    give(&ctx, &ended(&note, 42)).await;
    assert_eq!(asks(&p).len(), 1);
    // The read is no receipt.
    assert!(asked(&p).is_empty());
    give(&ctx, &receipt(&asks(&p)[0], 43, NEON, "clean")).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn nothing_but_the_exact_done_and_its_turn_opens_the_last_review() {
    for (case, why) in [
        ("prose", Some("no done that names")),
        ("generic", Some("no done that names")),
        ("step", Some("no done that names")),
        ("pr", Some("no done that names")),
        ("head", Some("no done that names")),
        ("note", Some("no done that names")),
        ("no-ask", Some("no done that names")),
        ("other-ask", Some("no done that names")),
        ("control-seat", Some("no done that names")),
        ("role", Some("no done that names")),
        ("host", Some("not of the turn")),
        ("after-the-turn", Some("not of the turn")),
        ("failed", Some("turn ended failed")),
        ("revoked", Some("revoked")),
        ("objection", None),
        ("objection-no-ask", None),
        ("objection-host", Some("not of the turn")),
        ("objection-after", Some("not of the turn")),
        ("objection-failed", Some("turn ended failed: the field")),
        ("objection-no-end", None),
        ("other-turn", None),
        ("other-seat", None),
        ("no-end", None),
    ] {
        let (mut p, unit, ctx, m) = contract(14).await;
        let answering = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        let note = requests(&p).remove(0);
        let mut done = word(&note, 41, case.starts_with("objection"));
        let mut end = ended(&note, 42);
        let about = done.env.about.as_mut().unwrap();
        match case {
            "generic" => (about.step, about.pr, about.head) = (None, None, None),
            "step" => about.step = Some("read-other".into()),
            "pr" => about.pr = Some(41),
            "head" => about.head = Some(NEXT.into()),
            "note" => about.note = Some("note-other".into()),
            "no-ask" | "objection-no-ask" => about.ask = None,
            "other-ask" => about.ask = Some("note-other".into()),
            "control-seat" => {
                done.env.seat_parts = None;
                done.env.seat = Some("designer".into());
            }
            "role" => done.env.role = Some("architect".into()),
            "host" | "objection-host" => done.env.sender = "bridge.host-b".into(),
            "after-the-turn" | "objection-after" => done.place.seq = 45,
            "failed" | "objection-failed" => {
                end.body["phase"] = json!("failed");
                end.body["outcome"] = json!("failed");
                end.body["ending"] = json!({"kind":"crashed"});
            }
            "other-turn" => end.body["notes"] = json!([{"id":"note-other"}]),
            "other-seat" => end.body["seat"]["name"] = json!("arch"),
            _ => (),
        }
        let mut d = reads();
        if case == "revoked" {
            let mut file = landing();
            file["landing"]["revoked"] = json!([{"identity":"bridge.host-a","through_seq":42}]);
            d.landing = serde_json::from_value(file).unwrap();
        }
        if case != "prose" {
            assert_eq!(d.handle(&ctx, &done).await, Handled::Done, "{case}");
        }
        if !case.ends_with("no-end") {
            assert_eq!(d.handle(&ctx, &end).await, Handled::Done, "{case}");
        }
        assert!(asks(&p).is_empty() && asked(&p).is_empty(), "{case}");
        let shown = reasons(&p, "contract-read");
        match why {
            Some(why) => assert!(shown.iter().any(|r| r.contains(why)), "{case}: {shown:?}"),
            None => assert!(shown.is_empty(), "{case}: {shown:?}"),
        }
        let backs = all(&p, "note.sendback").len();
        let objects = matches!(case, "objection" | "objection-no-ask");
        assert_eq!(backs, usize::from(objects), "{case}");
        assert_eq!(requests(&p).len(), 1, "{case}");
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_failed_read_escalates_once_per_turn_and_once_when_a_hold_ends() {
    let (mut p, unit, ctx, m) = contract(14).await;
    let answering = p.answer_requests(&unit).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["lander"]["hold_labels"] = json!({"demo":["hold"]});
    })
    .await;
    give(&ctx, &m).await;
    let note = requests(&p).remove(0);
    let mut first = ended(&note, 41);
    first.body["phase"] = json!("failed");
    first.body["outcome"] = json!("failed");
    first.body["ending"] = json!({"kind":"crashed"});
    give(&ctx, &first).await;
    revise(&p, "rules", "doc.rules.rules", |_| {}).await;
    give(&ctx, &changed(42)).await;
    assert_eq!(reasons(&p, "contract-read").len(), 1);
    assert_eq!(all(&p, "note.escalate").len(), 1);

    hold_label(&p, &ctx, 43, true).await;
    for seq in 44..=46 {
        revise(&p, "rules", "doc.rules.rules", |_| {}).await;
        give(&ctx, &changed(seq)).await;
        assert_eq!(reasons(&p, "contract-read").len(), 1);
        assert_eq!(all(&p, "note.escalate").len(), 1);
    }
    let mut second = ended(&note, 47);
    second.body["phase"] = json!("failed");
    second.body["outcome"] = json!("failed");
    second.body["ending"] = json!({"kind":"crashed"});
    give(&ctx, &second).await;
    revise(&p, "rules", "doc.rules.rules", |_| {}).await;
    give(&ctx, &changed(48)).await;
    assert_eq!(reasons(&p, "contract-read").len(), 2);
    assert_eq!(all(&p, "note.escalate").len(), 2);

    hold_label(&p, &ctx, 49, false).await;
    assert_eq!(reasons(&p, "contract-read").len(), 3);
    assert_eq!(all(&p, "note.escalate").len(), 3);
    give(&ctx, &changed(50)).await;
    assert_eq!(reasons(&p, "contract-read").len(), 3);
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_sent_read_alert_keeps_its_cause_across_upgrade_controller_and_slot_changes() {
    let (mut p, unit, ctx, m) = contract(14).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let note = requests(&p).remove(0);
    let mut end = ended(&note, 41);
    end.body["phase"] = json!("failed");
    end.body["outcome"] = json!("failed");
    end.body["ending"] = json!({"kind":"crashed"});
    give(&ctx, &end).await;
    assert_eq!(all(&p, "note.escalate").len(), 1);

    row::edit(&p, |row| {
        row["routing"]["review"]["intent"]
            .as_object_mut()
            .unwrap()
            .remove("cause");
        row["routing"]
            .as_object_mut()
            .unwrap()
            .remove("read_alerts");
    })
    .await;
    revise(&p, "rules", "doc.rules.rules", |_| {}).await;
    give(&ctx, &changed(42)).await;
    assert_eq!(all(&p, "note.escalate").len(), 1);

    for (seq, name) in [(43, "controller-2"), (44, "controller")] {
        revise(&p, "rules", "doc.rules.rules", |r| {
            for seat in r["seat"].as_array_mut().unwrap() {
                if seat["role"] == "controller" {
                    seat["name"] = json!(name);
                }
            }
        })
        .await;
        give(&ctx, &changed(seq)).await;
        assert_eq!(all(&p, "note.escalate").len(), 1);
    }

    row::edit(&p, |row| row["routing"]["review"] = Value::Null).await;
    revise(&p, "rules", "doc.rules.rules", |_| {}).await;
    give(&ctx, &changed(45)).await;
    assert_eq!(reasons(&p, "contract-read").len(), 1);
    assert_eq!(all(&p, "note.escalate").len(), 1);
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_read_alert_that_had_no_controller_is_told_once_there_is_one() {
    let (mut p, unit, ctx, m) = contract(14).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let note = requests(&p).remove(0);
    let mut seat = Value::Null;
    revise(&p, "rules", "doc.rules.rules", |r| {
        let seats = r["seat"].as_array_mut().unwrap();
        let at = seats.iter().position(|s| s["role"] == "controller");
        seat = seats.remove(at.unwrap());
    })
    .await;
    let mut end = ended(&note, 41);
    end.body["phase"] = json!("failed");
    end.body["outcome"] = json!("failed");
    end.body["ending"] = json!({"kind":"crashed"});
    give(&ctx, &end).await;
    assert_eq!(reasons(&p, "contract-read").len(), 1);
    assert!(all(&p, "note.escalate").is_empty());

    revise(&p, "rules", "doc.rules.rules", |r| {
        r["seat"].as_array_mut().unwrap().push(seat);
    })
    .await;
    for seq in [42, 43] {
        give(&ctx, &changed(seq)).await;
        assert_eq!(all(&p, "note.escalate").len(), 1);
        revise(&p, "rules", "doc.rules.rules", |_| {}).await;
    }
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

/// The designer's turn on this request fails.
fn failed(note: &Message, seq: u64) -> Message {
    let mut end = ended(note, seq);
    end.body["phase"] = json!("failed");
    end.body["outcome"] = json!("failed");
    end.body["ending"] = json!({"kind":"crashed"});
    end
}

#[tokio::test]
async fn the_end_of_a_hold_repeats_only_the_reason_that_stands() {
    let (mut p, unit, ctx, m) = contract(14).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let note = requests(&p).remove(0);
    give(&ctx, &failed(&note, 41)).await;
    let drop_designer = async || {
        revise(&p, "rules", "doc.rules.rules", |r| {
            let seats = r["seat"].as_array_mut().unwrap();
            seats.retain(|s| s["role"] != "designer");
        })
        .await;
    };
    drop_designer().await;
    give(&ctx, &changed(42)).await;
    let shown = reasons(&p, "contract-read");
    assert_eq!(shown.len(), 2, "{shown:?}");
    assert!(shown[0].contains("turn ended failed"), "{shown:?}");
    assert!(shown[1].contains("no single designer"), "{shown:?}");

    hold_label(&p, &ctx, 43, true).await;
    seat_designer(&p).await;
    give(&ctx, &changed(44)).await;
    assert_eq!(all(&p, "note.escalate").len(), 2);
    hold_label(&p, &ctx, 45, false).await;
    let shown = reasons(&p, "contract-read");
    assert_eq!(shown.len(), 3, "{shown:?}");
    assert!(shown[2].contains("turn ended failed"), "{shown:?}");

    // Both are known now, whichever the rules give.
    drop_designer().await;
    give(&ctx, &changed(46)).await;
    seat_designer(&p).await;
    give(&ctx, &changed(47)).await;
    assert_eq!(reasons(&p, "contract-read").len(), 3);
    assert_eq!(all(&p, "note.escalate").len(), 3);
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_read_alert_that_is_out_without_its_checkpoint_goes_to_no_other_controller() {
    let (mut p, unit, ctx, m) = contract(14).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let note = requests(&p).remove(0);
    give(&ctx, &failed(&note, 41)).await;
    assert_eq!(all(&p, "note.escalate").len(), 1);
    // The coordinator stopped between the note and the save.
    row::edit(&p, |row| {
        row["routing"]["review"]["sent"] = json!(false);
        let routing = row["routing"].as_object_mut().unwrap();
        routing.remove("read_alerts").unwrap();
    })
    .await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        change_controllers(r, "renamed")
    })
    .await;
    for seq in [42, 43] {
        give(&ctx, &changed(seq)).await;
        assert_eq!(reasons(&p, "contract-read").len(), 1);
        assert_eq!(all(&p, "note.escalate").len(), 1);
    }
    assert_eq!(row::saved(&ctx).await["routing"]["review"]["sent"], true);
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn hold_release_supersedes_an_escalation_whose_note_was_pending() {
    let (mut p, unit, ctx, m) = contract(14).await;
    let answering = p.answer_requests(&unit).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["lander"]["hold_labels"] = json!({"demo":["hold"]});
    })
    .await;
    give(&ctx, &m).await;
    let note = requests(&p).remove(0);
    hold_label(&p, &ctx, 41, true).await;
    let mut end = ended(&note, 42);
    end.body["phase"] = json!("failed");
    end.body["outcome"] = json!("failed");
    end.body["ending"] = json!({"kind":"crashed"});
    let pending = Dispatch {
        notes: Arc::new(HeldEscalations),
        ..reads()
    };
    assert_eq!(pending.handle(&ctx, &end).await, Handled::Done);
    let first = decisions(&p, "escalate").remove(0);
    assert!(all(&p, "note.escalate").is_empty());

    hold_label(&p, &ctx, 43, false).await;
    let said = decisions(&p, "escalate");
    assert_eq!(said.len(), 2);
    assert_eq!(said[1].body["supersedes"], json!(first.env.id));
    let notes = all(&p, "note.escalate");
    assert_eq!(notes.len(), 1);
    assert_eq!(
        notes[0].env.about.as_ref().unwrap().step.as_ref(),
        Some(&said[1].env.id)
    );
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

/// The designer's word with this text, held by EVT at its place.
fn says(p: &Player, note: &Message, id: &str, text: &str) -> Message {
    let mut m = word(note, 0, true);
    m.env.id = id.into();
    m.body["text"] = json!(text);
    inject(p, &mut m);
    m
}

/// The author pushes NEXT and says that it is ready, in five events from `at`.
async fn pushed(ctx: &Ctx, at: u64) {
    for m in push_events(at, HEAD, NEXT) {
        give(ctx, &m).await;
    }
}

fn push_events(at: u64, before: &str, head: &str) -> [Message; 5] {
    let mut push = pr(at, "synchronized-with-files", head, Some(12));
    push.body["files"] = json!(["contracts/demo/a.json"]);
    push.body["whole"] = json!(true);
    let mut next = writer(at + 1);
    next.body["id"] = json!(format!("20261220T090000Z-next-{at}"));
    next.body["start_head"] = json!(before);
    next.body["end_head"] = json!(head);
    next.body["family"] = json!("gpt");
    [
        push,
        next,
        pr(at + 2, "read", head, Some(12)),
        pr(at + 3, "unlabelled", head, None),
        ready(at + 4, head, Some(40)),
    ]
}

#[tokio::test(start_paused = true)]
async fn edits_go_to_the_author_whole_until_the_live_round_limit() {
    let (mut p, unit, ctx, m) = contract(14).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let note = requests(&p).remove(0);
    upgrade(&p, 20);
    // Longer than the reason of a decision can be.
    let long = "the bound is written out again. ".repeat(10_000);
    let edits =
        format!("[claude] (designer) Three edits.\n1. `a.json:1` {long}\n2. b\n3. the third");
    let edits = says(&p, &note, "edits-1", &edits);
    give(&ctx, &edits).await;
    // The same turn can still agree.
    assert!(all(&p, "note.sendback").is_empty());
    let at = edits.place.seq;
    for m in [&ended(&note, at + 1), &edits, &changed(at + 2)] {
        give(&ctx, m).await;
    }
    let (notes, said) = (all(&p, "note.sendback"), decisions(&p, "sendback"));
    assert_eq!((notes.len(), said.len()), (1, 1));
    let author: Seat = serde_json::from_value(writer(3).body["seat"].clone()).unwrap();
    assert_eq!(notes[0].env.recipient(), Some(author));
    let text = notes[0].body["text"].as_str().unwrap();
    for part in [long.trim_end(), "\n> 2. b\n> 3. the third\n"] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert_eq!(said[0].body["rule"], "contract-read");
    assert_eq!(said[0].body["note"]["id"], json!(notes[0].env.id));
    let place = format!("EVT {at} has the whole text of the designer; ");
    let reason = said[0].body["reason"].as_str().unwrap();
    assert!(reason.contains(&place), "{reason}");
    assert!(decisions(&p, "escalate").is_empty());

    // A Ready at the same head changes nothing, and is on record as a wait.
    give(&ctx, &ready(at + 3, HEAD, Some(40))).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);
    assert_eq!((requests(&p).len(), asks(&p).len()), (1, 0));
    let mut waits = decisions(&p, "park");
    waits.retain(|m| m.body["reason"].to_string().contains("sent back by"));
    assert_eq!(waits.len(), 1);

    pushed(&ctx, at + 4).await;
    let again = requests(&p);
    assert_eq!(again.len(), 2);
    let file = HostFile::new("contract-round-limit");
    file.set("contract_rounds = 4");
    let live = file.start(reads());
    assert_eq!(live.tuning.get().contract_rounds, 4);
    file.set("contract_rounds = 1");
    live.tuning.refresh();
    assert_eq!(live.tuning.get().contract_rounds, 1);
    for m in [word(&again[1], at + 9, true), ended(&again[1], at + 10)] {
        assert_eq!(live.handle(&ctx, &m).await, Handled::Done);
    }
    let shown = reasons(&p, "contract-read");
    assert_eq!(shown.len(), 1, "{shown:?}");
    let place = format!(
        "1 author round; EVT {} has the whole text of the designer; the designer requests more edits",
        at + 9
    );
    assert!(shown[0].contains(&place), "{shown:?}");
    assert_eq!(all(&p, "note.sendback").len(), 1);
    assert!(asks(&p).is_empty() && asked(&p).is_empty());
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test(start_paused = true)]
async fn two_designer_edit_rounds_can_end_in_a_pass() {
    let (mut p, unit, ctx, m) = contract(14).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    upgrade(&p, 20);
    let third = "3333333333333333333333333333333333333333";
    for (round, before, head) in [(1, HEAD, NEXT), (2, NEXT, third)] {
        let note = requests(&p).pop().unwrap();
        let text = format!("Change line {round}.\nThen update the example.");
        let edits = says(&p, &note, &format!("edits-{round}"), &text);
        give(&ctx, &edits).await;
        let mut end = ended(&note, edits.place.seq + 1);
        inject(&p, &mut end);
        give(&ctx, &end).await;
        assert_eq!(all(&p, "note.sendback").len(), round);
        let mut events = push_events(end.place.seq + 1, before, head);
        events[0].body["push"] = json!(77 + round);
        for mut m in events {
            inject(&p, &mut m);
            give(&ctx, &m).await;
        }
    }
    let note = requests(&p).pop().unwrap();
    let mut done = word(&note, 1000, false);
    let mut end = ended(&note, 1001);
    for m in [&mut done, &mut end] {
        inject(&p, m);
        give(&ctx, m).await;
    }
    assert_eq!(requests(&p).len(), 3);
    assert_eq!(asks(&p).len(), 1);
    assert!(reasons(&p, "contract-read").is_empty());
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

/// The findings of the first stage are with the author when the read ends.
#[tokio::test]
async fn edits_after_a_send_back_go_to_the_author_too() {
    let (mut p, unit, ctx, m) = contract(19).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let note = requests(&p).remove(0);
    upgrade(&p, 20);
    let mut finding = receipt(&asks(&p)[0], 0, NEON, "findings");
    finding.env.id = "finding-1".into();
    finding.body["evidence"] = json!("`src/b.rs:1` is wrong.");
    inject(&p, &mut finding);
    give(&ctx, &finding).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);
    let edits = says(&p, &note, "edits-1", "1. a\n2. b");
    let at = edits.place.seq;
    for m in [&edits, &ended(&note, at + 1), &changed(at + 2), &edits] {
        give(&ctx, m).await;
    }
    let (notes, said) = (all(&p, "note.sendback"), decisions(&p, "sendback"));
    assert_eq!((notes.len(), said.len()), (2, 2));
    assert_eq!(said[1].body["supersedes"], json!(said[0].env.id));
    let reason = said[1].body["reason"].as_str().unwrap();
    assert!(reason.contains(&format!("EVT {at} has")), "{reason}");
    let text = notes[1].body["text"].as_str().unwrap();
    for part in ["\n> 1. a\n> 2. b\n", "> `src/b.rs:1` is wrong."] {
        assert!(text.contains(part), "{part}: {text}");
    }
    assert_eq!(asks(&p).len(), 1);
    assert!(decisions(&p, "escalate").is_empty());
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

/// An excerpt or an undelivered note does not spend a correction round.
#[tokio::test]
async fn incomplete_edits_do_not_count_as_a_round() {
    for case in ["unsent", "cut", "gone"] {
        let file = HostFile::new(&format!("read-{case}"));
        file.set("sendback_note_bytes = 4096");
        let (p, unit, ctx, m) = contract(14).await;
        let answering = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        let note = requests(&p).remove(0);
        upgrade(&p, 20);
        let long = "1\n".repeat(230_000);
        let edits = match case {
            "gone" => word(&note, 41, true),
            _ => says(&p, &note, "edits-1", &long),
        };
        give(&ctx, &edits).await;
        let at = edits.place.seq;
        let end = ended(&note, at + 1);
        let mut d = file.start(reads());
        if case == "unsent" {
            d.notes = Arc::new(super::sendbacks::Lost {
                kind: "note.sendback",
                written: false,
            });
            let outcome = d.handle(&ctx, &end).await;
            assert!(matches!(outcome, Handled::Stuck(_)), "{outcome:?}");
        } else {
            assert_eq!(d.handle(&ctx, &end).await, Handled::Done, "{case}");
        }
        let sent = all(&p, "note.sendback");
        assert_eq!(sent.len(), usize::from(case != "unsent"), "{case}");
        if let Some(back) = sent.first() {
            let text = back.body["text"].as_str().unwrap();
            let sign = if case == "cut" {
                "nats stream get EVT"
            } else {
                "EVT no longer has"
            };
            assert!(text.contains(sign), "{case}");
            assert!(
                text.contains(&format!(
                    "`Designer contract read: **blocked**` comment with EVT {at}"
                )),
                "{case}"
            );
            if case == "cut" {
                assert!(
                    text.len() > 750_000,
                    "the cut fell back to the ordinary budget"
                );
            }
        }
        pushed(&ctx, at + 2).await;
        let again = requests(&p).pop().unwrap();
        file.set("contract_rounds = 1");
        let live = file.start(reads());
        for m in [word(&again, at + 7, true), ended(&again, at + 8)] {
            assert_eq!(live.handle(&ctx, &m).await, Handled::Done);
        }
        assert_eq!(all(&p, "note.sendback").len(), sent.len() + 1, "{case}");
        assert!(reasons(&p, "contract-read").is_empty(), "{case}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn designer_edits_take_priority_over_long_findings_within_the_note_limit() {
    for (budget, lines, limit, whole) in [
        (4096, 100, 4096, true),
        (262_144, 88_800, 960 << 10, true),
        (262_144, 90_000, 960 << 10, false),
    ] {
        let file = HostFile::new("read-room");
        file.set(&format!("sendback_note_bytes = {budget}"));
        let (p, unit, ctx, m) = contract(19).await;
        let answering = p.answer_requests(&unit).await;
        let d = file.start(reads());
        let give = async |m: &Message| assert_eq!(d.handle(&ctx, m).await, Handled::Done);
        give(&m).await;
        let note = requests(&p).remove(0);
        upgrade(&p, 20);
        let mut finding = receipt(&asks(&p)[0], 0, NEON, "findings");
        finding.env.id = "finding-1".into();
        finding.body["evidence"] = json!("`src/b.rs:1` is wrong.\n".repeat(1600));
        inject(&p, &mut finding);
        give(&finding).await;
        let edits = says(
            &p,
            &note,
            "edits-1",
            &format!("{}the last", "an edit\n".repeat(lines)),
        );
        give(&edits).await;
        give(&ended(&note, edits.place.seq + 1)).await;
        let back = all(&p, "note.sendback").pop().unwrap();
        assert!(back.body["text"].to_string().len() <= limit + 2);
        let text = back.body["text"].as_str().unwrap();
        assert_eq!(text.contains("\n> the last\n"), whole);
        assert_eq!(text.contains("\n> `src/b.rs:1` is wrong.\n"), whole);
        if !whole {
            assert!(text.contains("cut here; the EVT place has the rest"));
            assert!(!text.contains("and 1 more"));
        }
        assert!(answering.findings().is_empty());
    }
}

/// A pin update has no author to answer, and its takeover is refused.
#[tokio::test]
async fn a_refused_takeover_names_the_place_of_the_edits() {
    for bytes in [64, 1024] {
        let file = HostFile::new(&format!("read-pin-{bytes}"));
        file.set(&format!("escalation_bytes = {bytes}"));
        let (p, _unit, ctx) = setup_unopened(14, true, Some(MAIN), None).await;
        let mut opened = pr(5, "opened-with-files", HEAD, Some(12));
        opened.body["files"] = json!(["contracts/demo/a.json"]);
        give(&ctx, &opened).await;
        give(&ctx, &pr(6, "read", HEAD, Some(12))).await;
        super::sendbacks::pin_worker(&p, &ctx, 1).await;
        seat_designer(&p).await;
        give(&ctx, &pin_updater_ready(9, HEAD, Some(40))).await;
        let note = requests(&p).remove(0);
        give(&ctx, &word(&note, 41, true)).await;
        let (d, end) = (file.start(reads()), ended(&note, 42));
        let (done, ()) = tokio::join!(d.handle(&ctx, &end), async {
            p.hub
                .until(|h| {
                    let mut kept = h.stored().into_iter();
                    kept.any(|s| s.decode().unwrap().env.kind == "req.bridge.bind")
                })
                .await;
            let bind = all(&p, "req.bridge.bind").remove(0);
            let reply = Reply::refused("no such account").body(&bind.env.id);
            let bridge = p.connect("bridge.host-a");
            bridge.answer(&bind, reply).await.unwrap();
        });
        assert_eq!(done, Handled::Done);
        let shown = reasons(&p, "contract-read");
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert!(shown[0].contains("EVT 41 has"), "{shown:?}");
        let whole = shown[0].contains("no such account");
        assert_eq!(whole, bytes == 1024, "{shown:?}");
        assert!(all(&p, "note.sendback").is_empty());
    }
}

#[tokio::test]
async fn a_read_that_could_not_be_made_goes_to_a_person() {
    // The kept line can end before the words that say so.
    let late = format!("{}Could not read it.", " \n".repeat(200));
    for (name, bytes, why, shows) in [
        (
            "whole",
            1024,
            "[claude] (designer) Could not read the contract: its card is gone…",
            "the designer could not read this contract: [claude] (designer) Could not",
        ),
        ("short", 64, late.as_str(), ""),
        (
            "decision",
            1024,
            "Needs a human decision on the default.",
            "the designer needs a human decision",
        ),
    ] {
        let file = HostFile::new(&format!("unread-{name}"));
        file.set(&format!("escalation_bytes = {bytes}"));
        let (mut p, unit, ctx, m) = contract(14).await;
        let answering = p.answer_requests(&unit).await;
        let d = file.start(reads());
        let give = async |m: &Message| assert_eq!(d.handle(&ctx, m).await, Handled::Done);
        give(&m).await;
        let note = requests(&p).remove(0);
        upgrade(&p, 20);
        let word = if name == "short" {
            let mut word = word(&note, 1_000_000, true);
            word.body["text"] = json!(why);
            word
        } else {
            says(&p, &note, "unread-1", why)
        };
        give(&word).await;
        give(&ended(&note, word.place.seq + 1)).await;
        let shown = reasons(&p, "contract-read");
        assert_eq!(shown.len(), 1, "{name}: {shown:?}");
        for part in [
            format!("EVT {}", word.place.seq).as_str(),
            "0 author rounds",
            shows,
        ] {
            assert!(shown[0].contains(part), "{name}: {shown:?}");
        }
        if name == "short" {
            let excerpt = format!("0 author rounds; Excerpt: EVT {}", word.place.seq);
            assert!(shown[0].contains(&excerpt), "{shown:?}");
        } else if name == "whole" {
            assert!(shown[0].ends_with("its card is gone…"), "{shown:?}");
            assert!(!shown[0].contains("Excerpt: "), "{shown:?}");
        }
        assert!(all(&p, "note.sendback").is_empty() && asks(&p).is_empty());
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

/// A row from before #6151 has no mark on the objection. Its event decides, and
/// the kept line only where EVT does not have that.
#[tokio::test]
async fn an_objection_of_an_older_row_is_judged_by_its_event() {
    let late = format!("{}Could not read it.", " \n".repeat(200));
    for (name, held, text, line, person) in [
        ("cut", true, late.as_str(), r" \n \n \n…", true),
        ("edits", true, "1. an edit", "could not read", false),
        (
            "gone",
            false,
            "1. an edit",
            r"[claude]\ncould not read",
            true,
        ),
        ("slash", false, "1. an edit", r"\\ncould not read", false),
        (
            "hidden",
            false,
            "1. an edit",
            r"could\u{200b}not read",
            false,
        ),
    ] {
        let (p, unit, ctx, m) = contract(14).await;
        let answering = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        let note = requests(&p).remove(0);
        upgrade(&p, 20);
        let word = match held {
            true => says(&p, &note, "older-1", text),
            false => word(&note, 41, true),
        };
        give(&ctx, &word).await;
        row::edit(&p, |row| {
            let kept = &mut row["routing"]["read"]["objection"];
            assert_eq!(kept["id"], json!(word.env.id), "{name}");
            kept["text"] = json!(line);
            kept.as_object_mut().unwrap().remove("unread").unwrap();
        })
        .await;
        give(&ctx, &ended(&note, word.place.seq + 1)).await;
        let shown = reasons(&p, "contract-read");
        assert_eq!(shown.len(), usize::from(person), "{name}: {shown:?}");
        let backs = all(&p, "note.sendback").len();
        assert_eq!(backs, usize::from(!person), "{name}");
        assert!(answering.findings().is_empty());
    }
}

/// Nothing else needs the room that findings would have.
#[tokio::test]
async fn edits_alone_can_fill_the_note() {
    let file = HostFile::new("read-alone");
    file.set("sendback_note_bytes = 4096");
    let (p, unit, ctx, m) = contract(14).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let note = requests(&p).remove(0);
    upgrade(&p, 20);
    let text = format!("{}the last", "an edit\n".repeat(300));
    let edits = says(&p, &note, "edits-1", &text);
    give(&ctx, &edits).await;
    let end = ended(&note, edits.place.seq + 1);
    assert_eq!(file.start(reads()).handle(&ctx, &end).await, Handled::Done);
    let back = all(&p, "note.sendback").pop().unwrap();
    let encoded = back.body["text"].to_string().len();
    assert!((3073..=4096 + 2).contains(&encoded), "{encoded}");
    let text = back.body["text"].as_str().unwrap();
    assert!(text.ends_with("\n> the last\n"), "{text}");
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_unverified_sender_is_refused_and_a_later_done_lifts_an_objection() {
    let (p, unit, ctx, m) = contract(14).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let note = requests(&p).remove(0);
    let mut foreign = word(&note, 40, false);
    foreign.env.sender = "roles".into();
    let refused = reads().handle(&ctx, &foreign).await;
    assert!(matches!(refused, Handled::Refused(_)), "{refused:?}");
    let mut unread = word(&note, 41, true);
    unread.body["text"] = json!("Could not read it yet.");
    give(&ctx, &unread).await;
    give(&ctx, &word(&note, 42, false)).await;
    assert!(asks(&p).is_empty());
    give(&ctx, &ended(&note, 43)).await;
    assert_eq!(asks(&p).len(), 1);
    assert!(all(&p, "note.sendback").is_empty());
    assert!(reasons(&p, "contract-read").is_empty());
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_new_head_needs_a_read_of_its_own() {
    let (p, unit, ctx, m) = contract(14).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let old = requests(&p).remove(0);
    give(&ctx, &word(&old, 8, false)).await;
    let mut push = pr(10, "synchronized-with-files", NEXT, Some(12));
    push.body["files"] = json!(["contracts/demo/a.json"]);
    push.body["whole"] = json!(true);
    let mut next = writer(11);
    next.body["id"] = json!("20261220T090000Z-next");
    next.body["start_head"] = json!(HEAD);
    next.body["end_head"] = json!(NEXT);
    next.body["family"] = json!("gpt");
    for m in [
        push,
        next,
        pr(12, "read", NEXT, Some(12)),
        pr(13, "unlabelled", NEXT, None),
        ready(14, NEXT, Some(40)),
        ended(&old, 15),
    ] {
        give(&ctx, &m).await;
    }
    let notes = requests(&p);
    assert_eq!(notes.len(), 2);
    let said = decisions(&p, "forward");
    assert_eq!(said[1].body["supersedes"], json!(said[0].env.id));
    assert!(asks(&p).is_empty());
    let about = notes[1].env.about.as_ref().unwrap();
    assert_eq!(about.head.as_deref(), Some(NEXT));
    give(&ctx, &word(&notes[1], 16, false)).await;
    give(&ctx, &ended(&notes[1], 17)).await;
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_read_of_the_same_head_on_another_pull_request_does_not_count() {
    let (p, unit, ctx, m) = contract(14).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let old = requests(&p).remove(0);
    let mut close = pr(10, "opened", HEAD, None);
    close.body = json!({"kind":"pull-request-closed","closed_at":"2026-12-20T09:00:00Z"});
    give(&ctx, &close).await;
    let mut opened = pr(11, "opened-with-files", HEAD, Some(12));
    opened.body["files"] = json!(["contracts/demo/a.json"]);
    for mut m in [
        opened,
        pr(12, "read", HEAD, Some(12)),
        pr(13, "unlabelled", HEAD, None),
        ready(14, HEAD, Some(41)),
    ] {
        m.env.about.as_mut().unwrap().pr = Some(41);
        give(&ctx, &m).await;
    }
    let notes = requests(&p);
    assert_eq!(notes.len(), 2);
    assert_eq!(notes[1].env.about.as_ref().unwrap().pr, Some(41));
    give(&ctx, &word(&old, 15, false)).await;
    give(&ctx, &ended(&old, 16)).await;
    assert!(asks(&p).is_empty());
    give(&ctx, &word(&notes[1], 17, false)).await;
    give(&ctx, &ended(&notes[1], 18)).await;
    assert_eq!(asks(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

fn renew(id: &str) -> Message {
    let mut request = super::ask_again::step(id, |b| b["value"]["step"] = json!("read"));
    request.env.v = 4;
    request
}

#[tokio::test]
async fn a_renewal_is_judged_by_its_own_contract() {
    use super::ask_again::take;
    use crate::step::refusal;

    let (p, unit, ctx, _) = contract(14).await;
    let answering = p.answer_requests(&unit).await;
    let mut seen = 0;
    for side in ["ok", "bad"] {
        let dir = format!("coordinator/override.coordinator.v4.examples/{side}");
        for file in std::fs::read_dir(Path::new(CONTRACTS).join(&dir)).unwrap() {
            let name = file.unwrap().file_name().into_string().unwrap();
            let mut request = renew(&format!("ov-{side}-{seen}"));
            request.body = example(&format!("{dir}/{name}"))["body"].clone();
            let why = refusal(take(&reads(), &ctx, &request).await);
            let expected = match side {
                "ok" => "state has no such task",
                _ => "not an override.coordinator.v4",
            };
            assert!(why.contains(expected), "{name}: {why}");
            seen += 1;
        }
    }
    assert!(seen > 1);
    assert!(requests(&p).is_empty());
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_operator_renews_the_read_after_a_second_push_of_the_same_head() {
    use super::ask_again::{step, take};
    use crate::step::{refusal, set_aside};

    let (mut p, unit, ctx, _) = contract(14).await;
    let answering = p.answer_requests(&unit).await;
    let mut first = pr(7, "synchronized-with-files", HEAD, Some(12));
    first.body["push"] = json!(71);
    first.body["files"] = json!(["contracts/demo/a.json"]);
    first.body["whole"] = json!(true);
    give(&ctx, &first).await;
    give(&ctx, &pr(8, "read", HEAD, Some(12))).await;
    give(&ctx, &ready(9, HEAD, Some(40))).await;
    let old = requests(&p).remove(0);
    give(&ctx, &word(&old, 10, false)).await;
    give(&ctx, &ended(&old, 11)).await;
    let early = asks(&p).remove(0);
    upgrade(&p, 20);
    let mut push = pr(0, "synchronized-with-files", HEAD, Some(12));
    push.env.id = "same-head-push".into();
    push.body["push"] = json!(73);
    push.body["files"] = json!(["contracts/demo/a.json"]);
    push.body["whole"] = json!(true);
    inject(&p, &mut push);
    give(&ctx, &push).await;
    let mut read = pr(0, "read", HEAD, Some(12));
    read.env.id = "same-head-read".into();
    inject(&p, &mut read);
    give(&ctx, &read).await;
    let mut repeated = ready(0, HEAD, Some(40));
    repeated.env.id = "same-head-ready".into();
    inject(&p, &mut repeated);
    give(&ctx, &repeated).await;
    assert_eq!(requests(&p).len(), 1);

    let gate = step("ov-gate", |b| b["value"]["step"] = json!("again"));
    let why = refusal(take(&reads(), &ctx, &gate).await);
    assert!(why.contains("not served"), "{why}");
    let request = renew("ov-read");
    for (field, value) in [("head", json!(NEXT)), ("pr", json!(41))] {
        let mut stale = request.clone();
        stale.env.id = format!("stale-{field}");
        stale.body["item"][field] = value;
        let why = refusal(take(&reads(), &ctx, &stale).await);
        assert!(why.contains(HEAD), "{why}");
    }
    assert_eq!(requests(&p).len(), 1);
    let tail = ctx.hub.events_tail().await.unwrap().seq;
    let mut cut = reads();
    cut.notes = Arc::new(LoseAck);
    for d in [&cut, &reads()] {
        assert!(set_aside(take(d, &ctx, &request).await).is_empty());
    }
    let notes = requests(&p);
    let said = decisions(&p, "forward");
    assert_eq!((notes.len(), said.len()), (2, 2));
    let (fresh, decision) = (&notes[1], &said[1]);
    assert_ne!(fresh.env.id, old.env.id);
    assert_eq!(fresh.env.recipient(), Some(designer()));
    assert_eq!(decision.body["trigger"], tail);
    assert!(tail >= push.place.seq);
    assert!(said[0].body["trigger"].as_u64().unwrap() < push.place.seq);
    assert_eq!(decision.body["rule"], "contract-read");
    assert_eq!(decision.body["override"]["request"], request.env.id);
    assert_eq!(decision.body["supersedes"], said[0].env.id);
    assert_eq!(decision.body["note"]["id"], fresh.env.id);
    assert_eq!(about_asked(fresh)["step"], decision.env.id);

    let at = decision.place.seq;
    give(&ctx, &word(&old, at + 1, false)).await;
    give(&ctx, &ended(&old, at + 2)).await;
    give(&ctx, &receipt(&early, at + 3, NEON, "clean")).await;
    assert!(asked(&p).is_empty());
    give(&ctx, &word(fresh, at + 4, false)).await;
    assert_eq!(asks(&p).len(), 1);
    give(&ctx, &ended(fresh, at + 5)).await;
    let reviews = asks(&p);
    assert_eq!(reviews.len(), 2);
    assert!(asked(&p).is_empty());
    give(&ctx, &receipt(&reviews[1], at + 6, NEON, "clean")).await;
    assert_eq!(asked(&p).len(), 1);
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_cut_renewal_checks_the_push_and_rules_before_sending_a_new_note() {
    use super::ask_again::take;
    use crate::step::{CutNote, refusal, set_aside};

    for change in ["push", "rules", "published"] {
        let (mut p, unit, ctx, ready) = contract(14).await;
        let answering = p.answer_requests(&unit).await;
        give(&ctx, &ready).await;
        let old = requests(&p).remove(0);
        give(&ctx, &word(&old, 8, false)).await;
        give(&ctx, &ended(&old, 9)).await;
        upgrade(&p, 20);
        let once = HostFile::new("cut-read");
        once.set("step_tries = 1");
        let published = change == "published";
        let cut = Dispatch {
            notes: Arc::new(CutNote(published)),
            ..once.start(reads())
        };
        let request = renew("ov-read");
        let why = refusal(take(&cut, &ctx, &request).await);
        assert!(why.contains("no outcome after 1 tries"), "{why}");
        if change == "push" {
            let mut push = pr(0, "synchronized-with-files", HEAD, Some(12));
            push.env.id = "another-push".into();
            push.body["push"] = json!(73);
            push.body["files"] = json!(["contracts/demo/a.json"]);
            push.body["whole"] = json!(true);
            inject(&p, &mut push);
            give(&ctx, &push).await;
        } else {
            revise(&p, "rules", "doc.rules.rules", |r| {
                let designer = r["seat"].as_array_mut().unwrap().last_mut().unwrap();
                designer["model"] = json!("gemini-4-neon");
            })
            .await;
            give(&ctx, &changed(30)).await;
        }
        let outcome = take(&reads(), &ctx, &request).await;
        if published {
            assert!(set_aside(outcome).is_empty());
        } else {
            let why = refusal(outcome);
            let expected = if change == "push" {
                "visit has changed"
            } else {
                "rules changed"
            };
            assert!(why.contains(expected), "{change}: {why}");
        }
        let notes = requests(&p);
        let said = decisions(&p, "forward");
        assert_eq!(notes.len(), if published { 2 } else { 1 }, "{change}");
        assert_eq!(said.len(), notes.len(), "{change}");
        assert_eq!(
            said.last().unwrap().body["note"]["id"],
            notes.last().unwrap().env.id
        );
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_last_review_from_before_the_read_is_asked_for_again() {
    let (p, unit, ctx, m) = contract(19).await;
    let answering = p.answer_requests(&unit).await;
    // The settings show no units yet, so both stages go out.
    play(&ctx, &m).await;
    play(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
    assert_eq!((asks(&p).len(), requests(&p).len()), (2, 0));
    give(&ctx, &receipt(&asks(&p)[1], 42, CARBON, "clean")).await;
    assert!(asked(&p).is_empty());
    let note = requests(&p).remove(0);
    give(&ctx, &word(&note, 43, false)).await;
    give(&ctx, &ended(&note, 44)).await;
    assert!(asked(&p).is_empty());
    // The first stage stands.
    let notes = asks(&p);
    assert_eq!(notes.len(), 3);
    assert_eq!(notes[2].env.recipient(), notes[1].env.recipient());
    give(&ctx, &receipt(&notes[2], 45, CARBON, "clean")).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 3));
    assert!(answering.findings().is_empty());
}

/// The early last review is still out when the read opens. Its answer comes
/// before or after that of the review asked for again.
#[tokio::test]
async fn a_late_answer_to_an_early_last_review_asks_for_no_third() {
    for early_first in [true, false] {
        let (p, unit, ctx, m) = contract(19).await;
        let answering = p.answer_requests(&unit).await;
        // The settings show no units yet, so both stages go out.
        play(&ctx, &m).await;
        play(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
        assert_eq!(asks(&p).len(), 2);
        give(&ctx, &changed(42)).await;
        let note = requests(&p).remove(0);
        give(&ctx, &word(&note, 43, false)).await;
        give(&ctx, &ended(&note, 44)).await;
        let notes = asks(&p);
        assert_eq!(notes.len(), 3);
        assert_eq!(notes[2].env.recipient(), notes[1].env.recipient());
        let (early, again) = (&notes[1], &notes[2]);
        if early_first {
            let late = receipt(early, 45, CARBON, "clean");
            for _ in 0..2 {
                give(&ctx, &late).await;
                assert_eq!((asks(&p).len(), asked(&p).len()), (3, 0));
            }
            give(&ctx, &receipt(again, 46, CARBON, "clean")).await;
        } else {
            give(&ctx, &receipt(again, 45, CARBON, "clean")).await;
            give(&ctx, &receipt(early, 46, CARBON, "clean")).await;
        }
        assert_eq!((asks(&p).len(), asked(&p).len()), (3, 1), "{early_first}");
        assert_eq!(decisions(&p, "review").len(), 3);
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_change_of_the_policy_keeps_the_request() {
    let (p, unit, ctx, m) = contract(19).await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let note = requests(&p).remove(0);
    revise(&p, "rules", "doc.rules.rules", |r| r["review"] = policy(14)).await;
    give(&ctx, &changed(40)).await;
    give(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
    // One stage is enough now, but it was asked for before the read.
    assert!(asked(&p).is_empty());
    give(&ctx, &word(&note, 42, false)).await;
    give(&ctx, &ended(&note, 43)).await;
    assert_eq!((requests(&p).len(), asks(&p).len()), (1, 2));
    give(&ctx, &receipt(&asks(&p)[1], 44, NEON, "clean")).await;
    assert_eq!(asked(&p).len(), 1);
    assert!(answering.findings().is_empty());
}

/// The policy drops its last stage once the read is open. The first stage is
/// the last one now, and its review was asked for before the read.
#[tokio::test]
async fn a_first_review_from_before_the_read_cannot_become_the_last() {
    for answered_before in [false, true] {
        let (p, unit, ctx, m) = contract(19).await;
        let answering = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        let note = requests(&p).remove(0);
        give(&ctx, &word(&note, 41, false)).await;
        give(&ctx, &ended(&note, 42)).await;
        assert_eq!(asks(&p).len(), 1);
        let first = receipt(&asks(&p)[0], 43, NEON, "clean");
        if answered_before {
            give(&ctx, &first).await;
        }
        let before = asks(&p).len();
        assert_eq!(before, 1 + usize::from(answered_before));
        revise(&p, "rules", "doc.rules.rules", |r| {
            let stages = &mut r["review"]["rule"][0]["path"][0]["stage"];
            stages.as_array_mut().unwrap().pop().unwrap();
        })
        .await;
        give(&ctx, &changed(44)).await;
        let notes = asks(&p);
        assert_eq!(notes.len(), before + 1, "{answered_before}");
        let again = notes.last().unwrap();
        assert_eq!(again.env.recipient(), notes[0].env.recipient());
        // The early answer, late or repeated, neither counts nor asks anew.
        give(&ctx, &first).await;
        give(&ctx, &changed(45)).await;
        assert_eq!((asks(&p).len(), asked(&p).len()), (before + 1, 0));
        give(&ctx, &receipt(again, 46, NEON, "clean")).await;
        assert_eq!((asks(&p).len(), asked(&p).len()), (before + 1, 1));
        assert_eq!(requests(&p).len(), 1);
        assert!(decisions(&p, "escalate").is_empty());
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn without_an_independent_designer_the_reason_is_shown() {
    for case in ["none", "two", "wrote"] {
        let (p, unit, ctx, m) = contract(14).await;
        let answering = p.answer_requests(&unit).await;
        if case == "wrote" {
            give(&ctx, &designers_turn(8)).await;
        } else {
            revise(&p, "rules", "doc.rules.rules", |r| {
                let seats = r["seat"].as_array_mut().unwrap();
                let mut last = seats.pop().unwrap();
                if case == "two" {
                    seats.push(last.clone());
                    last["name"] = json!("designer-b");
                    seats.push(last);
                }
            })
            .await;
        }
        give(&ctx, &m).await;
        give(&ctx, &m).await;
        let shown = reasons(&p, "contract-read");
        assert_eq!(shown.len(), 1, "{case}");
        let why = if case == "wrote" {
            "designer wrote"
        } else {
            "no single designer"
        };
        assert!(shown[0].contains(why), "{shown:?}");
        assert!(requests(&p).is_empty() && asks(&p).is_empty());
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn an_ordinary_unit_has_no_read_and_an_unserved_area_no_landing() {
    for (files, read, lands) in [
        (json!(["units/tree/a.rs"]), false, true),
        (json!(["units/release/a.rs"]), false, true),
        (json!(["units/other/a.rs"]), false, false),
        (json!(["kit/src/a.rs"]), false, false),
        (json!([]), false, false),
        (
            json!(["contracts/demo/a.json", "units/tree/a.rs"]),
            true,
            false,
        ),
    ] {
        let (mut p, unit, ctx, m) = change(14, files.clone()).await;
        let answering = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        assert_eq!(requests(&p).len(), usize::from(read), "{files}");
        if let Some(note) = requests(&p).first() {
            give(&ctx, &word(note, 41, false)).await;
            give(&ctx, &ended(note, 42)).await;
        }
        give(&ctx, &receipt(&asks(&p)[0], 43, NEON, "clean")).await;
        give(&ctx, &changed(44)).await;
        assert_eq!(asked(&p).len(), usize::from(lands), "{files}");
        let shown = reasons(&p, "area-unserved").len();
        assert_eq!(shown, usize::from(!lands), "{files}");
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn an_unserved_area_alert_is_withdrawn_if_join_becomes_blocked_before_delivery() {
    for waived in [false, true] {
        let (p, unit, ctx, ready) = change(14, json!(["units/other/a.rs"])).await;
        let answering = p.answer_requests(&unit).await;
        give(&ctx, &ready).await;
        let key = "doc.rules.rules";
        let flow = json!([{"id":"test-first","steps":{"join":{"needs":["reviewed","tested"]}}}]);
        if waived {
            revise(&p, "rules", key, |r| {
                r["flow"] = flow.clone();
                super::landing::waive_join(r, "tested");
            })
            .await;
        }
        let original = altered::change_rules_during(
            &p,
            &ctx,
            &reads(),
            &receipt(&asks(&p)[0], 41, NEON, "clean"),
            |_, value| row::within(value)["routing"]["review"]["intent"]["rule"] == "area-unserved",
            |r| {
                if waived {
                    r.as_object_mut().unwrap().remove("waivers");
                } else {
                    r["flow"] = flow;
                }
            },
        )
        .await;
        assert!(reasons(&p, "area-unserved").is_empty());
        assert!(all(&p, "note.escalate").is_empty());
        revise(&p, "rules", key, |r| *r = original).await;
        give(&ctx, &changed(42)).await;
        assert_eq!(reasons(&p, "area-unserved").len(), 1);
        assert_eq!(all(&p, "note.escalate").len(), 1);
        assert!(asked(&p).is_empty());
        assert!(answering.findings().is_empty());
    }
}

/// The settings with `read_paths`, in a repository with units or without.
fn read_paths(units: bool) -> Dispatch {
    let mut file = landing();
    let gate = &mut file["github"]["gate"]["demo"];
    gate["read_paths"] = json!(["context/core.md", "context/roles/arch"]);
    if units {
        gate["units"]["repository"] = json!({"verdicts":["linux-x86_64"]});
    } else {
        gate["units"] = json!({"repository":{"verdicts":["linux-x86_64"]}});
    }
    gate["owner_bar"] = json!(true);
    gate["signoff_paths"] = json!(["context/roles/designer.md"]);
    Dispatch {
        landing: serde_json::from_value(file).unwrap(),
        ..played(false)
    }
}

#[tokio::test]
async fn combined_feedback_uses_the_space_needed_by_both_texts() {
    let files = json!(["context/core.md", "context/roles/designer.md"]);
    let (mut p, unit, ctx, ready) = change(14, files).await;
    let answering = p.answer_requests(&unit).await;
    let d = read_paths(false);
    assert_eq!(d.handle(&ctx, &ready).await, Handled::Done);
    let note = requests(&p).remove(0);
    upgrade(&p, 20);
    let mut architect = event("roles/evt.roles.blocked.v1.examples/ok/blocked", 0);
    architect.env.id = "architect-edits".into();
    architect.env.role = Some("architect".into());
    architect.env.seat = Some("arch".into());
    architect.env.about = all(&p, "note.signoff").remove(0).env.about;
    architect.body["text"] = json!(format!("{}Last architect edit.", "x".repeat(550 * 1024)));
    inject(&p, &mut architect);
    assert_eq!(d.handle(&ctx, &architect).await, Handled::Done);
    let edits = says(&p, &note, "designer-edits", "Last designer edit.");
    assert_eq!(d.handle(&ctx, &edits).await, Handled::Done);
    assert_eq!(
        d.handle(&ctx, &ended(&note, edits.place.seq + 1)).await,
        Handled::Done
    );
    let back = all(&p, "note.sendback").pop().unwrap();
    let text = back.body["text"].as_str().unwrap();
    assert!(text.contains("Last architect edit."));
    assert!(text.contains("Last designer edit."));
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_read_path_has_the_read_before_its_last_review() {
    let core = "context/core.md";
    for (files, units, read, signoff) in [
        (json!([core]), false, true, false),
        (json!([core]), true, true, false),
        (json!(["context/roles/architect.md"]), false, true, false),
        (json!(["context/other.md"]), false, false, false),
        (json!(["context/other.md"]), true, false, false),
        // A rename away from it: the comparison has both names.
        (json!(["context/moved.md", core]), false, true, false),
        (json!(["context/roles/designer.md"]), false, false, true),
        (
            json!([core, "context/roles/designer.md"]),
            false,
            true,
            true,
        ),
        (json!([core, "context/roles/designer.md"]), true, true, true),
        // Without units a contract is a path like any other.
        (json!(["contracts/demo/a.json"]), false, false, false),
        (json!(["contracts/demo/a.json"]), true, true, false),
    ] {
        let case = format!("{files}, units {units}");
        let contract = files[0] == "contracts/demo/a.json";
        let (mut p, unit, ctx, m) = change(14, files).await;
        let answering = p.answer_requests(&unit).await;
        let give = async |m: &Message| {
            let done = read_paths(units).handle(&ctx, m).await;
            assert_eq!(done, Handled::Done, "{case}: {}", m.env.kind);
        };
        give(&m).await;
        give(&m).await;
        let notes = requests(&p);
        assert_eq!(notes.len(), usize::from(read), "{case}");
        // The sign-off does not wait for the read.
        let signoffs = all(&p, "note.signoff").len();
        assert_eq!(signoffs, usize::from(signoff), "{case}");
        if signoff {
            give(&arch(40, HEAD)).await;
        }
        assert_eq!(asks(&p).len(), usize::from(!read), "{case}");
        if let Some(note) = notes.first() {
            assert_eq!(note.env.recipient(), Some(designer()));
            let decision = decisions(&p, "forward").remove(0);
            assert_eq!(decision.body["rule"], "contract-read");
            assert!(decision.env.id.starts_with("read-"), "{case}");
            assert_eq!(note.env.id, format!("note-{}", decision.env.id));
            let text = note.body["text"].as_str().unwrap();
            let reason = decision.body["reason"].as_str().unwrap();
            for said in [text, reason] {
                let named = said.to_lowercase().contains("contract");
                assert_eq!(named, contract, "{case}: {said}");
            }
            give(&word(note, 41, false)).await;
            assert!(asks(&p).is_empty(), "{case}");
            give(&ended(note, 42)).await;
        }
        assert_eq!(asks(&p).len(), 1, "{case}");
        assert!(asked(&p).is_empty(), "{case}");
        give(&receipt(&asks(&p)[0], 43, NEON, "clean")).await;
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1), "{case}");
        assert_eq!(requests(&p).len(), usize::from(read), "{case}");
        assert!(decisions(&p, "escalate").is_empty(), "{case}");
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_read_path_escalates_as_a_contract_does_and_names_none() {
    for (case, why) in [
        ("none", "the change needs the designer"),
        ("wrote", "the designer wrote this change"),
        (
            "unread",
            "0 author rounds; EVT 41 has the whole text of the designer; the designer could not read this change",
        ),
        ("no-done", "no done that names"),
    ] {
        let (p, unit, ctx, m) = change(14, json!(["context/core.md"])).await;
        let answering = p.answer_requests(&unit).await;
        let give = async |m: &Message| {
            let done = read_paths(false).handle(&ctx, m).await;
            assert_eq!(done, Handled::Done, "{case}: {}", m.env.kind);
        };
        match case {
            "none" => {
                revise(&p, "rules", "doc.rules.rules", |r| {
                    r["seat"].as_array_mut().unwrap().pop().unwrap();
                })
                .await;
            }
            "wrote" => give(&designers_turn(8)).await,
            _ => (),
        }
        give(&m).await;
        if let Some(note) = requests(&p).first() {
            if case == "unread" {
                let mut word = word(note, 41, true);
                word.body["text"] = json!("Could not read it: the file is gone.");
                give(&word).await;
            }
            give(&ended(note, 42)).await;
        }
        let shown = reasons(&p, "contract-read");
        assert_eq!(shown.len(), 1, "{case}: {shown:?}");
        assert!(shown[0].contains(why), "{case}: {shown:?}");
        assert!(!shown[0].contains("contract"), "{case}: {shown:?}");
        assert!(asks(&p).is_empty() && asked(&p).is_empty(), "{case}");
        assert!(answering.findings().is_empty());
    }
}

/// The hub takes the designer's note and its answer is lost.
struct LoseAck;
#[async_trait::async_trait]
impl Notes for LoseAck {
    async fn send(&self, hub: &dyn Hub, seat: &Seat, note: Draft) -> anyhow::Result<u64> {
        let read = note.kind == "note.assign";
        let seq = Inbox.send(hub, seat, note).await?;
        if read {
            return Err(hgl_ai_kit::HubError::Unreachable {
                url: "memory".into(),
                reason: "lost note acknowledgement".into(),
            }
            .into());
        }
        Ok(seq)
    }
}

#[tokio::test]
async fn restart_after_each_write_keeps_one_request() {
    for (point, after) in [
        (POOL, 0),
        (POOL, 1),
        (POOL, 2),
        (POOL, 3),
        ("evt.coordinator.decision", 0),
        ("evt.coordinator.decision", 1),
        ("evt.coordinator.decision", 2),
        ("note", 0),
    ] {
        let (p, unit, ctx, m) = contract(19).await;
        let answering = p.answer_requests(&unit).await;
        let mut d = reads();
        if point == "note" {
            d.notes = Arc::new(LoseAck);
        } else {
            p.hub.cut(point, after);
        }
        let outcome = d.handle(&ctx, &m).await;
        assert!(
            matches!(outcome, Handled::Stuck(_)),
            "{point} {after}: {outcome:?}"
        );
        // The designer can answer before the decision is on record.
        if let Some(note) = requests(&p).first() {
            give(&ctx, &word(note, 41, false)).await;
        }
        give(&ctx, &m).await;
        give(&ctx, &m).await;
        let (notes, said) = (requests(&p), decisions(&p, "forward"));
        assert_eq!((notes.len(), said.len()), (1, 1), "{point} {after}");
        assert_eq!(said[0].body["note"]["id"], json!(notes[0].env.id));
        let calls = p.hub.sent_calls();
        for id in [&notes[0].env.id, &said[0].env.id] {
            assert_eq!(calls.iter().filter(|(_, sent)| sent == id).count(), 1);
        }
        give(&ctx, &word(&notes[0], 41, false)).await;
        give(&ctx, &ended(&notes[0], 42)).await;
        give(&ctx, &receipt(&asks(&p)[0], 43, NEON, "clean")).await;
        assert_eq!(asks(&p).len(), 2, "{point} {after}");
        assert_eq!(requests(&p).len(), 1);
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_note_that_is_out_when_the_task_ends_gets_its_decision() {
    let (p, unit, ctx, m) = contract(19).await;
    let answering = p.answer_requests(&unit).await;
    let mut d = reads();
    d.notes = Arc::new(LoseAck);
    assert!(matches!(d.handle(&ctx, &m).await, Handled::Stuck(_)));
    assert!(decisions(&p, "forward").is_empty());
    let mut landed = event("lander/evt.lander.landed.v1.examples/ok/by-rules", 9);
    landed.env.about = status(9, MAIN).env.about;
    landed.env.about.as_mut().unwrap().issue = Some(12);
    give(&ctx, &landed).await;
    give(&ctx, &m).await;
    assert_eq!((requests(&p).len(), decisions(&p, "forward").len()), (1, 1));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn the_designer_read_still_precedes_final_review_after_early_join() {
    let (mut p, unit, ctx, m) = contract(14).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["flow"] = json!([{"id":"quick","steps":{"join":{"needs":[]}}}]);
    })
    .await;
    let _a = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let note = requests(&p).remove(0);
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 0));
    give(&ctx, &word(&note, 41, false)).await;
    give(&ctx, &ended(&note, 42)).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1));
    keeps_contracts(&mut p, &unit);
}
