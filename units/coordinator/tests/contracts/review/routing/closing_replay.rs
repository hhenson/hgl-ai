//! A PR that is staged and not in its row, a landing that names a PR alone,
//! and a lifetime that began before events the row has taken (#3389).
use super::*;

fn at(mut m: Message, head: &str) -> Message {
    m.env.about.as_mut().unwrap().head = Some(head.into());
    m
}

/// An event of the task's second pull request.
fn second(mut m: Message) -> Message {
    m.env.about.as_mut().unwrap().pr = Some(41);
    m
}

/// The delivery that proves PR 41's task saves its owner and not the row.
async fn staged_only(p: &Player, ctx: &Ctx, seq: u64) {
    p.hub.cut("doc.coordinator.pool", 0);
    let opened = second(pr(seq, "opened-with-files", NEXT, Some(12)));
    let cut = service().handle(ctx, &opened).await;
    assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
}

#[tokio::test]
async fn a_landing_of_a_staged_pr_needs_the_head_that_the_forge_stated() {
    for (row_has_pr, names_pr) in [(true, true), (false, true), (false, false)] {
        let why = format!("{row_has_pr} {names_pr}");
        let (p, ctx) = if row_has_pr {
            let (p, _, ctx, _) = setup_route(19, true, false).await;
            (p, ctx)
        } else {
            let (p, _, ctx) = setup_unopened(19, true, Some(MAIN), Some(writer(3))).await;
            (p, ctx)
        };
        staged_only(&p, &ctx, 19).await;
        let pr = names_pr.then_some(41);
        play(&ctx, &landed(20, Some(12), pr)).await;
        assert!(!ended(&ctx).await, "{why}");
        assert!(told(&p, "note.landed").is_empty(), "{why}");
        play(&ctx, &at(landed(21, Some(12), pr), NEXT)).await;
        assert!(ended(&ctx).await, "{why}");
        assert_eq!(told(&p, "note.landed").len(), 1, "{why}");
        assert_eq!(decisions(&p, "landed")[0].body["trigger"], 21, "{why}");
    }
}

/// An owner's landing by hand names the PR and no task. The PR can be bound
/// to its task only after it.
#[tokio::test]
async fn a_landing_that_names_a_pr_alone_waits_for_its_task() {
    for cut in [None, Some(0), Some(1)] {
        let (mut p, unit, ctx) = setup_unopened(19, true, Some(MAIN), Some(writer(3))).await;
        let landing = at(second(landed(20, None, None)), NEXT);
        play(&ctx, &landing).await;
        play(&ctx, &landing).await;
        assert!(!ended(&ctx).await);
        let bound = second(pr(21, "opened-with-files", NEXT, Some(12)));
        if let Some(after) = cut {
            p.hub.cut("doc.coordinator.pool", after);
            let first = service().handle(&ctx, &bound).await;
            assert!(matches!(first, Handled::Stuck(_)), "{after}: {first:?}");
        }
        play(&ctx, &bound).await;
        play(&ctx, &at(pull(22, 41, "pull-request-merged"), NEXT)).await;
        play(&ctx, &issue(23, "issue-closed")).await;
        assert!(ended(&ctx).await);
        assert_eq!(told(&p, "note.landed").len(), 1);
        assert!(all(&p, "note.closed").is_empty());
        let end = decisions(&p, "landed");
        assert_eq!((end.len(), &end[0].body["trigger"]), (1, &json!(20)));
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_landing_kept_with_its_pr_does_not_end_the_task_at_another_head() {
    let (p, _, ctx) = setup_unopened(19, true, Some(MAIN), Some(writer(3))).await;
    play(&ctx, &second(landed(20, None, None))).await;
    play(&ctx, &second(pr(21, "opened-with-files", NEXT, Some(12)))).await;
    play(&ctx, &at(pull(22, 41, "pull-request-merged"), NEXT)).await;
    assert!(!ended(&ctx).await);
    assert!(told(&p, "note.landed").is_empty());
    play(&ctx, &at(landed(23, None, Some(41)), NEXT)).await;
    assert!(ended(&ctx).await);
    assert_eq!(told(&p, "note.landed").len(), 1);
}

/// Put the events in EVT in this order, past the places of the setup.
fn store<const N: usize>(p: &Player, mut events: [Message; N]) -> [Message; N] {
    upgrade(p, 19);
    for m in &mut events {
        inject(p, m);
    }
    events
}

/// The first PR's end, the opening, and the second PR's candidate.
fn lifetimes(p: &Player, end: [Message; 2]) -> [Message; 9] {
    let [a, b] = end;
    let mut labelled = event("forge/evt.forge.issue.v1.examples/ok/labelled", 137);
    labelled.env.about.as_mut().unwrap().repo = Some("demo".into());
    labelled.body["number"] = json!(12);
    labelled.body["names"][2] = json!("risk:sensitive");
    let mut wrote = writer(136);
    wrote.body["family"] = json!("gpt");
    store(
        p,
        [
            a,
            b,
            issue(130, "issue-opened"),
            labelled,
            second(pr(131, "opened-with-files", HEAD, Some(12))),
            second(pr(132, "read", HEAD, Some(12))),
            second(pr(133, "unlabelled", HEAD, None)),
            wrote,
            ready(135, HEAD, Some(41)),
        ],
    )
}

fn closure() -> [Message; 2] {
    [
        pull(120, 40, "pull-request-closed"),
        issue(121, "issue-closed"),
    ]
}

fn landing() -> [Message; 2] {
    [
        pull(120, 40, "pull-request-merged"),
        landed(121, Some(12), Some(40)),
    ]
}

/// The event at `late` comes after all the others.
fn delayed(events: &[Message; 9], late: usize) -> Vec<&Message> {
    let mut order: Vec<_> = events.iter().collect();
    let m = order.remove(late);
    order.push(m);
    order
}

#[tokio::test]
async fn a_lifetime_keeps_the_events_that_came_before_it_began_here() {
    // The opening comes last, to an ended row, or the end does, to a row
    // that already took the opening for its own.
    for (end, late, action) in [
        (closure(), 2, "closed"),
        (landing(), 2, "landed"),
        (landing(), 1, "landed"),
    ] {
        let (mut p, unit, ctx, _) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        let events = lifetimes(&p, end);
        fold(&p, &events[3]).await;
        for m in delayed(&events, late) {
            play(&ctx, m).await;
        }
        let why = format!("{action} {late}");
        assert!(!ended(&ctx).await, "{why}");
        let row = one(&ctx).await;
        assert_eq!(row.pr, Some(41), "{why}");
        let ready_at = row.choice.as_ref().map(|c| c.ready_at);
        assert_eq!(ready_at, Ok(events[8].place.seq), "{why}");
        assert_eq!(decisions(&p, action).len(), 1, "{why}");
        let kind = format!("note.{action}");
        assert!(told(&p, &kind).contains(&key(&own()[0])), "{why}");
        // The review of the candidate is asked for once.
        let of_new = |p: &Player| {
            let mut asks = asks(p);
            asks.retain(|m| m.env.about.as_ref().unwrap().pr == Some(41));
            asks.len()
        };
        assert_eq!(of_new(&p), 1, "{why}");
        if late == 2 {
            // Its reviewer is first bound after the opening.
            let bind = all(&p, "req.bridge.bind").pop().unwrap();
            assert_eq!(bind.body["worker"]["role"], "review", "{why}");
            assert_eq!(bind.body["number"], 1, "{why}");
            assert_eq!(bind.body["life"], events[2].place.seq, "{why}");
        }
        let calls = p.hub.sent_calls();
        for m in &events {
            play(&ctx, m).await;
        }
        assert_eq!(p.hub.sent_calls(), calls, "{why}");
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_cut_while_a_lifetime_reads_its_events_again_loses_none() {
    for late in [2, 1] {
        let mut cuts = 0;
        for after in 0.. {
            let (mut p, unit, ctx, _) = setup_route(19, true, false).await;
            let answering = p.answer_requests(&unit).await;
            let events = lifetimes(&p, landing());
            fold(&p, &events[3]).await;
            let order = delayed(&events, late);
            let (last, before) = order.split_last().unwrap();
            for m in before {
                play(&ctx, m).await;
            }
            p.hub.cut("doc.coordinator.pool", after);
            let outcome = service().handle(&ctx, last).await;
            if outcome == Handled::Done {
                break;
            }
            cuts += 1;
            // Another event of the task can come before the same one again.
            if after % 2 == 1 {
                play(&ctx, &events[8]).await;
            }
            play(&ctx, last).await;
            let why = format!("{late} {after}");
            assert!(!ended(&ctx).await, "{why}");
            let row = one(&ctx).await;
            assert_eq!(row.pr, Some(41), "{why}");
            let ready_at = row.choice.as_ref().map(|c| c.ready_at);
            assert_eq!(ready_at, Ok(events[8].place.seq), "{why}");
            assert_eq!(decisions(&p, "landed").len(), 1, "{why}");
            assert_eq!(told(&p, "note.landed").len(), 1, "{why}");
            assert!(answering.findings().is_empty());
            assert_eq!(p.check_published(&unit), Vec::<String>::new());
        }
        // The end, its record and note, the new row and each event.
        assert!(cuts > 8, "{late}: {cuts}");
    }
}

/// The room is offered at the opening, which is where the lifetime begins
/// here. A task that gets none has its refusal on record, once.
#[tokio::test]
async fn a_label_from_before_the_lifetime_began_here_gets_its_worker() {
    for room in [true, false] {
        let (p, unit, ctx, labelled) = setup().await;
        let answering = p.answer_requests(&unit).await;
        let own = |mut m: Message| {
            m.env.about = labelled.env.about.clone();
            m.body["number"] = labelled.body["number"].clone();
            m
        };
        let mut again = labelled.clone();
        again.env.id = "labelled-again".into();
        let [first, closed, opened, again] = store(
            &p,
            [
                labelled.clone(),
                own(issue(120, "issue-closed")),
                own(issue(121, "issue-opened")),
                again,
            ],
        );
        fold(&p, &first).await;
        play(&ctx, &first).await;
        play(&ctx, &closed).await;
        fold(&p, &again).await;
        play(&ctx, &again).await;
        if !room {
            revise(&p, "rules", "doc.rules.rules", |r| {
                r["tasks_in_hand"] = json!(0)
            })
            .await;
        }
        let said = |p: &Player| (all(p, "note.assign").len(), decisions(p, "park").len());
        assert_eq!(said(&p), (1, 0));
        let want = if room { (2, 0) } else { (1, 1) };
        for m in [&opened, &opened, &again] {
            play(&ctx, m).await;
            assert_eq!(said(&p), want);
        }
        assert!(answering.findings().is_empty());
    }
}

/// A late landing ends the task and opens it again in one delivery, while its
/// first bind is open. The void gets no answer, but its number is void by the
/// next look (#4854), or was already by the first.
#[tokio::test]
async fn a_number_found_void_in_a_delivery_is_not_asked_for_again_in_it() {
    for asked in [true, false] {
        let (p, _, ctx, labelled) = setup().await;
        let mut opened = labelled.clone();
        opened.body = issue(121, "issue-opened").body;
        opened.body["number"] = labelled.body["number"].clone();
        opened.env.id = "opened-again".into();
        let mut again = labelled.clone();
        again.env.id = "labelled-again".into();
        let landing = crate::room::end(&labelled, 120, true);
        let [first, landing, opened, again] = store(&p, [labelled, landing, opened, again]);
        let binds = || all(&p, "req.bridge.bind");
        for m in [&first, &opened, &again] {
            if m.env.id != opened.env.id {
                fold(&p, m).await;
            }
            with_silence(service(), &p, &ctx, m, "host-a").await;
        }
        let open = binds()[0].body.clone();
        assert_eq!(open["number"], 1);
        assert!(binds().iter().all(|b| b.body["number"] == 1));
        assert!(all(&p, "note.assign").is_empty());

        let bridge = p.connect("bridge.host-a");
        let doc = json!({"seat":open["worker"],"repo":"hgl-ai",
            "issue":first.body["number"],"bindings":[],"voided":[1]});
        let known = binds().len();
        let (ctx, voids) = if asked {
            (ctx, Some(doc))
        } else {
            let bridge = bridge.clone();
            let write = async move {
                bridge.doc_create(IMPL_DOC, doc).await.unwrap();
            };
            let look = |name: &str, v: &Value| name == IMPL_DOC && v.is_null();
            (altered::during(&ctx, look, Box::pin(write)), None)
        };
        let answers = async {
            if let Some(doc) = voids {
                super::asked(&p, known + 1).await;
                let void = binds().pop().unwrap();
                assert_eq!(void.body["void"], true);
                bridge.doc_create(IMPL_DOC, doc).await.unwrap();
                p.clock.set(void.env.until.unwrap());
            }
            let known = known + usize::from(asked);
            super::asked(&p, known + 1).await;
            let bind = binds().pop().unwrap();
            let reply = Reply::done().body(&bind.env.id);
            bridge.answer(&bind, reply).await.unwrap();
        };
        let d = service();
        let (outcome, ()) = tokio::join!(d.handle(&ctx, &landing), answers);
        assert_eq!(outcome, Handled::Done);
        assert_eq!(binds().pop().unwrap().body["number"], 2, "{asked}");
        assert_eq!(all(&p, "note.assign").len(), 1, "{asked}");
    }
}

/// The task is offered the room of its own event, so the redelivery finds the
/// open step before it looks for others.
#[tokio::test]
async fn a_cut_offer_to_the_task_that_was_opened_again_records_its_refusal() {
    const REFUSED: &str = "bind refused: tree in use";
    let mut late = 0;
    for after in 0.. {
        let (mut p, unit, ctx, labelled) = setup().await;
        let answering = p.answer_requests(&unit).await;
        let own = |mut m: Message| {
            m.env.about = labelled.env.about.clone();
            m.body["number"] = labelled.body["number"].clone();
            m
        };
        let mut again = labelled.clone();
        again.env.id = "labelled-again".into();
        let [first, closed, opened, again] = store(
            &p,
            [
                labelled.clone(),
                own(issue(120, "issue-closed")),
                own(issue(121, "issue-opened")),
                again,
            ],
        );
        fold(&p, &first).await;
        play(&ctx, &first).await;
        play(&ctx, &closed).await;
        fold(&p, &again).await;
        drop(answering);
        p.fixtures = p
            .fixtures
            .reply("req.bridge.bind.v1", Reply::refused("tree in use"));
        let _answering = p.answer_requests(&unit).await;
        let parks = |p: &Player| {
            let mut found = decisions(p, "park");
            found.retain(|m| m.body["reason"] == REFUSED);
            found.len()
        };
        assert_eq!(all(&p, "req.bridge.bind").len(), 1);
        p.hub.cut("doc.coordinator.pool", after);
        let outcome = service().handle(&ctx, &opened).await;
        if outcome == Handled::Done {
            break;
        }
        let binds = all(&p, "req.bridge.bind");
        if binds.len() > 1 {
            late += usize::from(parks(&p) == 0);
            // The bridge made the number of the open bind void.
            let last = &binds.last().unwrap().body;
            let doc = json!({"seat":last["worker"],"repo":"hgl-ai",
                "issue":labelled.body["number"],"bindings":[],"voided":[last["number"]]});
            let bridge = p.connect("bridge.host-a");
            bridge.doc_create(IMPL_DOC, doc).await.unwrap();
        }
        for _ in 0..2 {
            play(&ctx, &opened).await;
        }
        assert_eq!(parks(&p), 1, "{after}");
        // The first lifetime's bind. Then the offer's, the one under its later
        // label, and the one that the cut left open once more.
        let sent = all(&p, "req.bridge.bind").len();
        assert!(sent <= 4, "{after}: {sent}");
        assert_eq!(all(&p, "note.assign").len(), 1, "{after}");
    }
    assert!(late >= 1, "no cut between a refusal and its record");
}

/// The first lifetime's end, both openings, and a candidate of the same PR.
fn same_pr(p: &Player, end: [Message; 2], issue_first: bool) -> [Message; 9] {
    let [a, b] = end;
    let mut labelled = event("forge/evt.forge.issue.v1.examples/ok/labelled", 135);
    labelled.env.about.as_mut().unwrap().repo = Some("demo".into());
    labelled.body["number"] = json!(12);
    labelled.body["names"][2] = json!("risk:sensitive");
    let mut wrote = writer(136);
    wrote.body["family"] = json!("gpt");
    let mut opened = [
        issue(130, "issue-opened"),
        pr(131, "opened-with-files", HEAD, Some(12)),
    ];
    if !issue_first {
        opened.reverse();
    }
    let [c, d] = opened;
    store(
        p,
        [
            a,
            b,
            c,
            d,
            pr(132, "read", HEAD, Some(12)),
            pr(133, "unlabelled", HEAD, None),
            labelled,
            wrote,
            ready(137, HEAD, Some(40)),
        ],
    )
}

#[tokio::test]
async fn an_old_pr_opened_after_its_issue_is_the_tasks_again() {
    // In order, or with the issue's opening, the PR's, its read or the Ready
    // delivered last.
    for late in [None, Some(2), Some(3), Some(4), Some(8)] {
        let (mut p, unit, ctx, _) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        let events = same_pr(&p, closure(), true);
        fold(&p, &events[6]).await;
        let order = late.map_or_else(|| events.iter().collect(), |n| delayed(&events, n));
        for m in order {
            play(&ctx, m).await;
        }
        for m in &events {
            play(&ctx, m).await;
        }
        assert!(!ended(&ctx).await, "{late:?}");
        let row = one(&ctx).await;
        assert_eq!(row.pr, Some(40), "{late:?}");
        let ready_at = row.choice.map(|c| c.ready_at);
        assert_eq!(ready_at, Ok(events[8].place.seq), "{late:?}");
        assert_eq!(decisions(&p, "closed").len(), 1, "{late:?}");
        // Its landing ends this lifetime, too.
        play(&ctx, &landed(200, Some(12), Some(40))).await;
        assert!(ended(&ctx).await, "{late:?}");
        assert_eq!(decisions(&p, "landed").len(), 1, "{late:?}");
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_cleared_reviewer_is_bound_again_for_a_task_opened_again() {
    let (mut p, unit, ctx, m) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    let first = all(&p, "req.bridge.bind").pop().unwrap();
    let reviewer = first.body["worker"].clone();
    assert_eq!(reviewer["role"], "review");
    assert_eq!(first.body["number"], 1);
    assert!(first.body.get("again").is_none());
    bridge_wrote(&p, &first).await;
    let events = same_pr(&p, closure(), true);
    fold(&p, &events[6]).await;
    let opened = events[2].place.seq;
    let (end, next) = events.split_at(2);
    for m in end {
        play(&ctx, m).await;
    }
    assert!(ended(&ctx).await);
    assert!(told(&p, "note.closed").contains(&key(&reviewer)));
    clear(&p, 0, &reviewer).await;
    for m in next.iter().chain(next) {
        play(&ctx, m).await;
    }
    let binds = all(&p, "req.bridge.bind");
    assert_eq!(binds.len(), 2);
    assert_eq!(binds[1].body["worker"], reviewer);
    assert_eq!(binds[1].body["again"], true);
    assert_eq!(binds[1].body["life"], opened);
    assert_eq!(binds[1].body["number"], 2);
    let asks = asks(&p);
    assert_eq!(asks.len(), 2);
    assert_eq!(asks[1].env.recipient(), asks[0].env.recipient());
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// EVT does not have these when the lifetime begins, so none is read again.
#[tokio::test]
async fn what_comes_before_an_old_prs_opening_is_kept_for_it() {
    let (p, unit, ctx, _) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &pull(20, 40, "pull-request-closed")).await;
    play(&ctx, &issue(21, "issue-closed")).await;
    play(&ctx, &issue(30, "issue-opened")).await;
    labels(&p, &ctx, 31, "demo", 12, "sensitive").await;
    let mut wrote = writer(36);
    wrote.body["family"] = json!("gpt");
    for m in [
        wrote,
        ready(35, HEAD, Some(40)),
        pr(34, "unlabelled", HEAD, None),
        pr(33, "read", HEAD, Some(12)),
    ] {
        play(&ctx, &m).await;
    }
    assert_eq!(one(&ctx).await.pr, None);
    play(&ctx, &pr(32, "opened-with-files", HEAD, Some(12))).await;
    let row = one(&ctx).await;
    assert_eq!(row.pr, Some(40));
    assert_eq!(row.choice.map(|c| c.ready_at), Ok(35));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_old_pr_opened_before_its_issue_must_open_after_it() {
    // In order, or with the PR's opening or the issue's delivered last.
    for late in [None, Some(2), Some(3)] {
        let (p, unit, ctx, _) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        let events = same_pr(&p, closure(), false);
        fold(&p, &events[6]).await;
        let order = late.map_or_else(|| events.iter().collect(), |n| delayed(&events, n));
        for m in order {
            play(&ctx, m).await;
        }
        // The forge states a Ready's supplement as an opening. The PR was
        // open already, so it is none.
        play(&ctx, &pr(190, "opened-with-files", HEAD, Some(12))).await;
        let row = one(&ctx).await;
        assert_eq!(row.pr, None, "{late:?}");
        assert!(row.choice.is_err(), "{late:?}");
        play(&ctx, &pull(200, 40, "pull-request-closed")).await;
        play(&ctx, &pr(201, "opened", HEAD, None)).await;
        let row = one(&ctx).await;
        assert_eq!(row.pr, Some(40), "{late:?}");
        // The Ready came before this opening.
        let why = row.choice.unwrap_err();
        assert!(why.contains("waiting for Ready"), "{late:?}: {why}");
        // The next one counts, though its supplement comes after it.
        for m in [
            ready(202, HEAD, Some(40)),
            pr(203, "opened-with-files", HEAD, Some(12)),
            pr(204, "read", HEAD, Some(12)),
            pr(205, "unlabelled", HEAD, None),
        ] {
            play(&ctx, &m).await;
        }
        let ready_at = one(&ctx).await.choice.map(|c| c.ready_at);
        assert_eq!(ready_at, Ok(202), "{late:?}");
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_landing_before_an_old_prs_opening_is_kept_for_it() {
    for merge in [true, false] {
        let (p, unit, ctx, _) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &pull(20, 40, "pull-request-closed")).await;
        play(&ctx, &issue(21, "issue-closed")).await;
        play(&ctx, &issue(30, "issue-opened")).await;
        play(&ctx, &landed(40, Some(12), Some(40))).await;
        if merge {
            play(&ctx, &pull(39, 40, "pull-request-merged")).await;
        }
        assert!(!ended(&ctx).await, "{merge}");
        assert!(told(&p, "note.landed").is_empty(), "{merge}");
        play(&ctx, &pr(32, "opened-with-files", HEAD, Some(12))).await;
        assert!(ended(&ctx).await, "{merge}");
        let end = decisions(&p, "landed");
        assert_eq!((end.len(), &end[0].body["trigger"]), (1, &json!(40)));
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn an_old_pr_that_landed_does_not_come_back() {
    let (p, unit, ctx, _) = setup_route(19, true, false).await;
    let answering = p.answer_requests(&unit).await;
    let events = same_pr(&p, landing(), true);
    fold(&p, &events[6]).await;
    for m in &events {
        play(&ctx, m).await;
    }
    assert!(!ended(&ctx).await);
    let row = one(&ctx).await;
    assert_eq!(row.pr, None);
    assert!(row.choice.is_err());
    assert!(answering.findings().is_empty());
}

/// A step keeps the life that it was made in, and one that an earlier version saved
/// names none, whatever the row says by the next try (#5250).
#[tokio::test]
async fn a_land_ask_goes_out_again_with_the_life_that_its_step_saved() {
    use super::super::landing::{
        asked as landings, give,
        silence::{tries, unheard},
    };
    for marked in [true, false] {
        let (mut p, unit, ctx, _) = setup_route(14, true, false).await;
        let answering = p.answer_requests(&unit).await;
        let events = same_pr(&p, closure(), true);
        fold(&p, &events[6]).await;
        for m in &events {
            give(&ctx, m).await;
        }
        let life = events[2].place.seq;
        drop(answering);
        // The lander is not running.
        let clean = receipt(&asks(&p)[0], 200, NEON, "clean");
        unheard(&p, &ctx, &clean).await;
        assert_eq!(landings(&p)[0].body, json!({"life":life}));
        revise(&p, "coordinator", "doc.coordinator.pool", |d| {
            d["row"]["closing"]["started"] = json!(life - 1);
            if !marked {
                let land = &mut d["row"]["routing"]["land"];
                land["request"] = json!("older-ask");
                land.as_object_mut().unwrap().remove("life");
            }
        })
        .await;
        for seq in [201, 202] {
            p.clock.advance(chrono::Duration::seconds(300));
            unheard(&p, &ctx, &changed(seq)).await;
        }
        let ids = tries(&p);
        assert_eq!(ids.len(), 3, "{marked}");
        assert_eq!(ids[1], ids[2], "{marked}");
        assert_eq!(ids[0] == ids[1], marked);
        let last = landings(&p).pop().unwrap();
        assert_eq!(last.env.id, ids[2], "{marked}");
        let body = if marked {
            json!({"life":life})
        } else {
            json!({})
        };
        assert_eq!(last.body, body, "{marked}");
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_saved_end_names_its_trigger_even_when_published_in_another_evt() {
    use super::super::landing::restored::remake;
    for legacy in [false, true] {
        // Only the second lifetime has a PR. Otherwise the old review
        // decision is republished before the saved end and takes place 51.
        let (p, _, ctx) = coding().await;
        let original = ctx.hub.stream_state("evt.forge.pr").await.unwrap().created;
        upgrade(&p, 48);
        let mut close = issue(50, "issue-closed");
        inject(&p, &mut close);
        assert_eq!(close.place.seq, 50);
        p.hub.cut("evt.coordinator.decision", 0);
        assert!(matches!(
            service().handle(&ctx, &close).await,
            Handled::Stuck(_)
        ));
        assert!(ended(&ctx).await);
        if legacy {
            revise(&p, "coordinator", "doc.coordinator.pool", |d| {
                d["row"]["closing"]["end"]
                    .as_object_mut()
                    .unwrap()
                    .remove("trigger_in");
            })
            .await;
        }

        remake(&p);
        upgrade(&p, 38);
        let mut open = issue(40, "issue-opened");
        inject(&p, &mut open);
        let mut pr = pr(41, "opened-with-files", HEAD, Some(12));
        inject(&p, &mut pr);
        upgrade(&p, 48);
        let mut later = issue(50, "issue-closed");
        inject(&p, &mut later);
        assert_eq!(later.place.seq, 50);
        // The opening reaches the service after both closures have the same number.
        p.hub.cut("evt.coordinator.decision", 0);
        assert!(matches!(
            service().handle(&ctx, &open).await,
            Handled::Stuck(_)
        ));
        for _ in 0..2 {
            play(&ctx, &open).await;
            let ends = decisions(&p, "closed");
            assert_eq!(ends.len(), 1);
            assert_eq!(ends[0].place.seq, 51);
            assert_eq!(ends[0].body["trigger"], 50);
            if legacy {
                assert!(ends[0].body.get("trigger_evt_created").is_none());
            } else {
                assert_eq!(ends[0].body["trigger_evt_created"], json!(original));
            }
        }
    }
}

/// EVT is made again between the end and the opening, whose places are then below
/// those of the end or the same (#6238).
#[tokio::test]
async fn an_opening_in_a_later_evt_starts_a_lifetime_whatever_its_place() {
    use super::super::landing::restored::{remake, unmark};
    for (at, marked) in [(20, true), (60, true), (20, false), (60, false)] {
        let why = format!("{at} {marked}");
        let (p, _, ctx, _) = setup_route(19, true, false).await;
        // The PR closes at the place where it opens again.
        play(&ctx, &pull(at + 2, 40, "pull-request-closed")).await;
        play(&ctx, &issue(60, "issue-closed")).await;
        assert!(ended(&ctx).await, "{why}");
        if !marked {
            unmark(&ctx).await;
        }
        remake(&p);
        play(&ctx, &issue(at, "issue-opened")).await;
        assert!(!ended(&ctx).await, "{why}");
        labels(&p, &ctx, at + 1, "demo", 12, "sensitive").await;
        play(&ctx, &pr(at + 2, "opened-with-files", HEAD, Some(12))).await;
        assert_eq!(one(&ctx).await.pr, Some(40), "{why}");
        // In one EVT the place alone still tells: an older closure ends nothing.
        play(&ctx, &pull(at + 4, 40, "pull-request-closed")).await;
        play(&ctx, &issue(at - 1, "issue-closed")).await;
        assert!(!ended(&ctx).await, "{why}");
        // The two ends are at one place, or not.
        play(&ctx, &issue(at.max(55) + 5, "issue-closed")).await;
        assert!(ended(&ctx).await, "{why}");
        assert_eq!(decisions(&p, "closed").len(), 1, "{why}");
        let mut notes = all(&p, "note.closed");
        assert_eq!(notes.len(), 2, "{why}");
        let last = notes.pop().unwrap();
        assert_ne!(last.env.id, notes[0].env.id, "{why}");
        assert_eq!(last.env.to, notes[0].env.to, "{why}");
    }
}

/// The landing is of an earlier EVT than the PR's new opening, at a higher place or
/// at the same one.
#[tokio::test]
async fn a_kept_landing_of_an_earlier_evt_does_not_land_a_pr_that_opened_since() {
    use super::super::landing::restored::{remake, unmark};
    for (at, marked) in [(80, true), (32, true), (80, false), (32, false)] {
        let why = format!("{at} {marked}");
        let (p, _, ctx, _) = setup_route(19, true, false).await;
        play(&ctx, &pull(20, 40, "pull-request-closed")).await;
        play(&ctx, &issue(21, "issue-closed")).await;
        play(&ctx, &issue(30, "issue-opened")).await;
        play(&ctx, &landed(at, Some(12), Some(40))).await;
        assert!(!ended(&ctx).await, "{why}");
        if !marked {
            unmark(&ctx).await;
        }
        remake(&p);
        play(&ctx, &pr(32, "opened-with-files", HEAD, Some(12))).await;
        assert!(!ended(&ctx).await, "{why}");
        play(&ctx, &landed(33, Some(12), Some(40))).await;
        assert!(ended(&ctx).await, "{why}");
        assert_eq!(decisions(&p, "landed")[0].body["trigger"], 33, "{why}");
    }
}

/// The old landing comes only when its PR has opened again, by an `unskip`.
#[tokio::test]
async fn a_landing_of_an_earlier_evt_that_comes_late_ends_and_corrects_nothing() {
    use super::super::landing::restored::{kept, remake};
    for (at, names_pr) in [(80, true), (32, true), (80, false)] {
        let why = format!("{at} {names_pr}");
        let (p, _, ctx, _) = setup_route(19, true, false).await;
        play(&ctx, &pull(20, 40, "pull-request-closed")).await;
        play(&ctx, &issue(21, "issue-closed")).await;
        play(&ctx, &issue(30, "issue-opened")).await;
        let old = kept(&p, landed(at, Some(12), names_pr.then_some(40)));
        remake(&p);
        play(&ctx, &pr(32, "opened-with-files", HEAD, Some(12))).await;
        play(&ctx, &old).await;
        assert!(!ended(&ctx).await, "{why}");
        play(&ctx, &pull(34, 40, "pull-request-closed")).await;
        play(&ctx, &issue(35, "issue-closed")).await;
        assert!(ended(&ctx).await, "{why}");
        play(&ctx, &old).await;
        assert!(decisions(&p, "landed").is_empty(), "{why}");
        // One of this lifetime still corrects the end.
        play(&ctx, &landed(36, Some(12), Some(40))).await;
        assert_eq!(decisions(&p, "landed")[0].body["trigger"], 36, "{why}");
    }
}

#[tokio::test]
async fn a_landing_kept_with_a_pr_before_its_task_was_known_is_of_its_own_lifetime() {
    use super::super::landing::restored::remake;
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    play(&ctx, &at(second(landed(80, None, None)), NEXT)).await;
    play(&ctx, &pull(20, 40, "pull-request-closed")).await;
    play(&ctx, &issue(21, "issue-closed")).await;
    assert!(ended(&ctx).await);
    remake(&p);
    play(&ctx, &issue(20, "issue-opened")).await;
    play(&ctx, &second(pr(32, "opened-with-files", NEXT, Some(12)))).await;
    assert!(!ended(&ctx).await);
    play(&ctx, &at(landed(33, None, Some(41)), NEXT)).await;
    assert!(ended(&ctx).await);
    assert_eq!(decisions(&p, "landed")[0].body["trigger"], 33);
}

/// The stop comes while a lifetime reads its events, and EVT is made again.
#[tokio::test]
async fn a_lifetime_reads_a_later_evt_from_its_start() {
    use super::super::landing::restored::remake;
    for marked in [true, false] {
        let (p, _, ctx, _) = setup_route(19, true, false).await;
        play(&ctx, &pull(20, 40, "pull-request-closed")).await;
        play(&ctx, &issue(21, "issue-closed")).await;
        play(&ctx, &issue(30, "issue-opened")).await;
        revise(&p, "coordinator", "doc.coordinator.pool", |d| {
            let closing = &mut d["row"]["closing"];
            closing["replay"] = json!(60);
            if marked {
                closing["replay_in"] = closing["started_in"].clone();
            }
        })
        .await;
        remake(&p);
        let mut events = [
            pr(0, "opened-with-files", HEAD, Some(12)),
            pr(0, "read", HEAD, Some(12)),
        ];
        for (n, m) in events.iter_mut().enumerate() {
            m.env.id = format!("fresh-{n}");
            inject(&p, m);
        }
        if !marked {
            // Its place is no sign: today's EVT has come as far.
            upgrade(&p, 60);
        }
        // The first is not delivered before the second.
        play(&ctx, &events[1]).await;
        assert_eq!(one(&ctx).await.pr, Some(40), "{marked}");
    }
}

/// The forge states a Ready's supplement as an opening, too, and that can come first.
#[tokio::test]
async fn a_landing_counts_from_the_earliest_opening_that_is_known() {
    for landing_first in [true, false] {
        let (p, _, ctx, _) = setup_route(19, true, false).await;
        play(&ctx, &pull(20, 40, "pull-request-closed")).await;
        play(&ctx, &issue(21, "issue-closed")).await;
        play(&ctx, &issue(30, "issue-opened")).await;
        play(&ctx, &pr(50, "opened-with-files", HEAD, Some(12))).await;
        let landing = landed(40, Some(12), Some(40));
        let opening = pr(32, "opened", HEAD, Some(12));
        let order = if landing_first {
            [&landing, &opening]
        } else {
            [&opening, &landing]
        };
        play(&ctx, order[0]).await;
        assert!(!ended(&ctx).await, "{landing_first}");
        play(&ctx, order[1]).await;
        assert!(ended(&ctx).await, "{landing_first}");
        assert_eq!(decisions(&p, "landed")[0].body["trigger"], 40);
    }
}

#[tokio::test]
async fn a_landing_that_names_no_pr_is_judged_by_the_pr_that_it_comes_to_match() {
    use super::super::landing::restored::remake;
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    play(&ctx, &pull(20, 40, "pull-request-closed")).await;
    play(&ctx, &issue(21, "issue-closed")).await;
    play(&ctx, &issue(30, "issue-opened")).await;
    play(&ctx, &second(pr(31, "opened-with-files", NEXT, Some(12)))).await;
    // At the head of the PR that is not followed.
    play(&ctx, &landed(80, Some(12), None)).await;
    remake(&p);
    play(&ctx, &pull(29, 41, "pull-request-closed")).await;
    play(&ctx, &pr(32, "opened-with-files", HEAD, Some(12))).await;
    assert!(!ended(&ctx).await);
    play(&ctx, &landed(34, Some(12), Some(40))).await;
    assert!(ended(&ctx).await);
    assert_eq!(decisions(&p, "landed")[0].body["trigger"], 34);
}

/// The landing was set apart from the PR of an earlier lifetime at the same head.
#[tokio::test]
async fn a_landing_that_names_no_pr_can_come_to_match_a_new_one() {
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    play(&ctx, &pull(20, 40, "pull-request-closed")).await;
    play(&ctx, &issue(21, "issue-closed")).await;
    play(&ctx, &issue(30, "issue-opened")).await;
    play(&ctx, &pr(50, "opened-with-files", HEAD, Some(12))).await;
    play(&ctx, &landed(40, Some(12), None)).await;
    assert!(!ended(&ctx).await);
    // What came before it is delivered late. Both PRs are open until the merge.
    let opened = second(pr(32, "opened-with-files", HEAD, Some(12)));
    let refused = service().handle(&ctx, &opened).await;
    assert!(matches!(refused, Handled::Refused(_)), "{refused:?}");
    assert!(!ended(&ctx).await);
    let merged = service()
        .handle(&ctx, &pull(39, 41, "pull-request-merged"))
        .await;
    assert_eq!(merged, Handled::Done);
    assert!(ended(&ctx).await);
    assert_eq!(decisions(&p, "landed")[0].body["trigger"], 40);
}

#[tokio::test]
async fn a_landing_that_only_counts_again_hides_no_second_open_pr() {
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    play(&ctx, &pull(20, 40, "pull-request-closed")).await;
    play(&ctx, &issue(21, "issue-closed")).await;
    play(&ctx, &issue(30, "issue-opened")).await;
    play(&ctx, &second(pr(31, "opened-with-files", HEAD, Some(12)))).await;
    // Of PR 40, at a head that it does not have.
    play(&ctx, &at(landed(40, Some(12), Some(40)), NEXT)).await;
    let opened = service()
        .handle(&ctx, &pr(32, "opened-with-files", HEAD, Some(12)))
        .await;
    assert_eq!(opened, Handled::Refused("conflicting PR for task".into()));
    assert!(!ended(&ctx).await);
    assert!(decisions(&p, "landed").is_empty());
}
