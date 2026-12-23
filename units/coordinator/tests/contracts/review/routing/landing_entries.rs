//! Which entry of the lander's queue an answer is of (#3389), and what the
//! lander says of the signoff.
use super::*;

/// The lander's queue holds this console entry for issue 12 at HEAD.
async fn lists(p: &Player, request: &str) {
    let mut ask = status(1, MAIN);
    ask.env.id = request.into();
    ask.env.about.as_mut().unwrap().issue = Some(12);
    queue(p, Some(&ask)).await;
}
async fn land(ctx: &Ctx) -> Value {
    standing(ctx).await["routing"]["land"].clone()
}
fn told(p: &Player) -> Vec<String> {
    let said = decisions(p, "escalate").into_iter();
    said.map(|m| m.body["reason"].as_str().unwrap().to_owned())
        .collect()
}
fn sent_back(p: &Player) -> usize {
    all(p, "note.sendback").len()
}
fn failed(seq: u64, request: &str) -> Message {
    names(refusal(seq, "build_failed", "BLOCKED", false), request)
}

/// A reviewed change at HEAD, just before its land ask.
async fn reviewed() -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, m) = setup_route(14, true, false).await;
    revise(&p, "rules", "doc.rules.rules", carries).await;
    let reviewing = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    drop(reviewing);
    let clean = receipt(&asks(&p)[0], 41, NEON, "clean");
    (p, unit, ctx, clean)
}

/// The lander takes the next ask into this entry, or a new one of its own.
/// Its queue's view is still owed.
async fn taken(p: &Player, ctx: &Ctx, clean: &Message, entry: Option<&str>) {
    let d = lands();
    let (outcome, ()) = tokio::join!(d.handle(ctx, clean), async {
        p.hub.until(|_| !asked(p).is_empty()).await;
        let ask = asked(p).remove(0);
        let mut reply = Reply::accepted();
        reply.value = Some(json!({"request":entry.unwrap_or(&ask.env.id)}));
        let answer = reply.body(&ask.env.id);
        p.connect("lander").answer(&ask, answer).await.unwrap();
    });
    assert_eq!(outcome, Handled::Done);
    assert_eq!(asked(p).len(), 1);
}

#[tokio::test]
async fn an_older_entrys_answer_says_nothing_of_the_one_that_the_reply_names() {
    for entry in [None, Some("console-b")] {
        let (p, _, ctx, clean) = reviewed().await;
        taken(&p, &ctx, &clean, entry).await;
        let own = asked(&p)[0].env.id.clone();
        let entry = entry.unwrap_or(&own);
        assert_eq!(land(&ctx).await["entry"], entry);
        // The view still shows the ended entry, or nothing yet.
        for view in [Some("console-a"), None] {
            give(&ctx, &failed(42, "console-a")).await;
            match view {
                Some(old) => lists(&p, old).await,
                None => queue(&p, None).await,
            }
            give(&ctx, &changed(43)).await;
            let step = land(&ctx).await;
            assert_eq!(
                (&step["state"], &step["entry"]),
                (&json!("Queued"), &json!(entry))
            );
            assert_eq!((sent_back(&p), told(&p).len()), (0, 0), "{entry}");
        }
        // Its own failed gate goes back.
        give(&ctx, &failed(44, entry)).await;
        assert_eq!((sent_back(&p), asked(&p).len()), (1, 1), "{entry}");
    }
}

#[tokio::test]
async fn the_answer_to_an_entry_can_come_before_the_reply_that_names_it() {
    let (mut p, unit, ctx, clean) = reviewed().await;
    let d = lands();
    let (outcome, ()) = tokio::join!(d.handle(&ctx, &clean), async {
        p.hub.until(|_| !asked(&p).is_empty()).await;
        p.clock.set(asked(&p)[0].env.until.unwrap());
    });
    assert_eq!(outcome, Handled::Done);
    p.clock.advance(RETRY);
    let mut reply = Reply::accepted();
    reply.value = Some(json!({"request":"console-b"}));
    p.fixtures = p.fixtures.reply("req.lander.land.v1", reply);
    let _a = p.answer_requests(&unit).await;
    // It ended while the step had no word of where its ask went.
    give(&ctx, &failed(42, "console-b")).await;
    assert_eq!(land(&ctx).await["entry"], "console-b");
    assert_eq!(sent_back(&p), 1);
}

#[tokio::test]
async fn a_report_belongs_to_the_attempt_whose_work_it_names() {
    // The report on the second entry comes before the step stands in it.
    let (mut p, unit, ctx, _a) = queued(carries).await;
    give(&ctx, &stall(42)).await;
    lists(&p, "console-b").await;
    give(&ctx, &changed(43)).await;
    assert_eq!(land(&ctx).await["entry"], "console-b");
    queue(&p, None).await;
    unrun(&p, 44, MAIN, Some(42)).await;
    give(&ctx, &names(no_gate(44, 42), "console-b")).await;
    assert_eq!((asked(&p).len(), told(&p).len()), (2, 0));
    keeps_contracts(&mut p, &unit);

    // A late report on the first one, for the same `main`, renews nothing.
    let (mut p, unit, ctx, _a) = queued(carries).await;
    lists(&p, "console-b").await;
    give(&ctx, &changed(42)).await;
    queue(&p, None).await;
    unrun(&p, 43, MAIN, Some(46)).await;
    give(&ctx, &names(no_gate(43, 46), "console-b")).await;
    give(&ctx, &stall(45)).await;
    assert_eq!(asked(&p).len(), 1);
    give(&ctx, &stall(46)).await;
    assert_eq!((asked(&p).len(), told(&p).len()), (2, 0));
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn an_entry_in_force_finds_its_faults_itself_before_any_step() {
    let (mut p, unit, ctx, _a) = console_asked().await;
    give(&ctx, &names(status(42, MAIN), "console-ask")).await;
    // A second console entry is listed, and the first one's answer is late.
    lists(&p, "console-b").await;
    for _ in 0..2 {
        give(&ctx, &failed(43, "console-ask")).await;
        give(&ctx, &changed(44)).await;
    }
    assert!(land(&ctx).await.is_null());
    assert_eq!(sent_back(&p), 0);
    // The signoff still counts, and the step stands in that entry.
    give(&ctx, &arch(45, HEAD)).await;
    assert_eq!(land(&ctx).await["entry"], "console-b");
    assert_eq!((sent_back(&p), asked(&p).len()), (0, 0));
    keeps_contracts(&mut p, &unit);

    // An entry that has ended is no entry in force, listed or not.
    let (mut p, unit, ctx, _a) = console_asked().await;
    give(&ctx, &failed(43, "console-ask")).await;
    assert_eq!(sent_back(&p), 1);
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_status_before_the_prs_task_is_proved_reaches_the_step() {
    for breaks in [true, false] {
        let mut wrote = writer(3);
        wrote.body["family"] = json!("gpt");
        let (mut p, unit, ctx) = setup_unopened(14, true, Some(MAIN), Some(wrote)).await;
        revise(&p, "rules", "doc.rules.rules", carries).await;
        let _a = p.answer_requests(&unit).await;
        lists(&p, "console-ask").await;
        let mut said = names(stands(8, MAIN, "missing"), "console-ask");
        if breaks {
            said.body["review"] = json!({"breaks_at":NEXT});
        }
        give(&ctx, &said).await;
        for m in [
            pr(5, "opened-with-files", HEAD, Some(12)),
            pr(6, "read", HEAD, Some(12)),
            ready(7, HEAD, Some(40)),
        ] {
            give(&ctx, &m).await;
        }
        give(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
        let step = land(&ctx).await;
        assert_eq!(
            (&step["entry"], asked(&p).len()),
            (&json!("console-ask"), 0)
        );
        if breaks {
            assert_eq!(step["status"], json!([8, NEXT]));
            let why = told(&p);
            assert!(why.len() == 1 && why[0].contains(NEXT), "{why:?}");
        } else {
            assert_eq!(step["denied_at"], 8);
        }
        keeps_contracts(&mut p, &unit);
    }
}

/// The lander finds the review to hold, and the signoff so.
fn signs(seq: u64, signoff: &str) -> Message {
    let mut m = status(seq, MAIN);
    let lines = m.body["lines"].as_array_mut().unwrap();
    let line = lines.iter_mut().find(|l| l["name"] == "sign-off").unwrap();
    line["status"] = json!(signoff);
    m
}

#[tokio::test]
async fn a_signoff_that_only_the_lander_misses_is_asked_for_once_more() {
    for counts in [true, false] {
        let (mut p, unit, ctx, _a) = console_asked().await;
        let notes = |p: &Player| all(p, "note.signoff").len();
        give(&ctx, &arch(45, HEAD)).await;
        assert_eq!((notes(&p), told(&p).len()), (1, 0));
        let said = |seq, signoff| names(signs(seq, signoff), "console-ask");
        // The lander did not come to judge it: that is no disagreement.
        let mut unread = said(46, "missing");
        unread.body["lines"][0]["status"] = json!("missing");
        give(&ctx, &unread).await;
        assert_eq!(notes(&p), 1);
        for m in [said(47, "missing"), changed(48), said(47, "missing")] {
            give(&ctx, &m).await;
            assert_eq!((notes(&p), told(&p).len()), (2, 0));
        }
        let last = all(&p, "note.signoff").pop().unwrap();
        let text = last.body["text"].as_str().unwrap();
        assert!(text.contains("EVT 47"), "{text}");
        // The earlier signoff again is no new one.
        give(&ctx, &arch(45, HEAD)).await;
        assert!(!standing(&ctx).await["routing"]["signoff"].is_null());
        let mut fresh = arch(49, HEAD);
        fresh.env.id = "signed-again".into();
        fresh.body["evidence"] = json!("Read again at this head.");
        give(&ctx, &fresh).await;
        assert!(standing(&ctx).await["routing"]["signoff"].is_null());
        assert_eq!(told(&p).len(), 0);
        let next = said(50, if counts { "holds" } else { "missing" });
        for m in [&next, &changed(51), &next] {
            give(&ctx, m).await;
        }
        let why = told(&p);
        assert_eq!((notes(&p), why.len()), (2, usize::from(!counts)));
        if counts {
            assert_eq!(land(&ctx).await["signoff_after"], 0);
        } else {
            assert!(why[0].contains("finds no signoff"), "{}", why[0]);
        }
        assert!(asked(&p).is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_signoff_that_no_bar_here_asks_for_goes_to_the_controller() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    let said = |seq| re(&p, signs(seq, "missing"));
    let events = [said(42), changed(43), said(44)];
    for m in &events {
        give(&ctx, m).await;
    }
    let why = told(&p);
    assert_eq!(why.len(), 1);
    assert!(why[0].contains("finds no signoff"), "{}", why[0]);
    assert!(all(&p, "note.signoff").is_empty());
    keeps_contracts(&mut p, &unit);
}
