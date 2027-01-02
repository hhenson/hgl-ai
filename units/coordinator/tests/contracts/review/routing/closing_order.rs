//! Ends when events come late, twice or out of order, or name another PR.
use super::{super::sendbacks, *};

fn at(mut m: Message, head: &str) -> Message {
    m.env.about.as_mut().unwrap().head = Some(head.into());
    m
}

/// An event of the task's second pull request.
fn second(mut m: Message) -> Message {
    m.env.about.as_mut().unwrap().pr = Some(41);
    m
}

/// It opens at HEAD, the head of the first one.
async fn open_second(ctx: &Ctx) {
    play(ctx, &second(pr(22, "opened-with-files", HEAD, Some(12)))).await;
    play(ctx, &second(pr(23, "read", HEAD, Some(12)))).await;
    play(ctx, &second(pr(25, "unlabelled", HEAD, None))).await;
}

async fn refused(ctx: &Ctx, m: &Message) {
    let outcome = service().handle(ctx, m).await;
    assert!(matches!(outcome, Handled::Refused(_)), "{outcome:?}");
}

/// Play the events in this order and its reverse. Each is for one place.
async fn both_ways(events: [Message; 2], check: impl AsyncFn(&Player, &Ctx)) {
    let [a, b] = events;
    for order in [[&a, &b], [&b, &a]] {
        let (p, unit, ctx, _) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        for m in order {
            play(&ctx, m).await;
        }
        check(&p, &ctx).await;
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn only_the_landing_of_the_head_that_merged_ends_the_task() {
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    let landing = at(landed(26, Some(12), Some(40)), NEXT);
    refused(&ctx, &landed(21, Some(12), Some(77))).await;
    play(&ctx, &at(pull(22, 40, "pull-request-merged"), NEXT)).await;
    for wrong in [
        landed(23, Some(12), Some(77)),
        landed(24, Some(12), Some(40)),
        landed(25, Some(12), None),
    ] {
        refused(&ctx, &wrong).await;
        assert!(!ended(&ctx).await);
    }
    assert!(all(&p, "note.landed").is_empty());
    play(&ctx, &landing).await;
    assert!(ended(&ctx).await);
    assert_eq!(told(&p, "note.landed").len(), 1);
}

/// Why the ends of tasks were put off or refused.
fn unlanded(p: &Player) -> Vec<String> {
    let mut found = decisions(p, "park");
    found.retain(|m| m.body["rule"] == "task-end");
    let why = |m: &Message| m.body["reason"].as_str().unwrap().to_owned();
    found.iter().map(why).collect()
}

/// The kit gives the forge's event only once the landing is done with, so
/// the landing cannot wait for it as an error (#3407).
#[tokio::test]
async fn a_landing_is_kept_until_the_forge_states_its_head() {
    let landing = at(landed(20, Some(12), Some(40)), NEXT);
    let merged = at(pull(23, 40, "pull-request-merged"), NEXT);
    for (states, cut) in [
        (merged.clone(), None),
        (pr(23, "synchronized", NEXT, Some(12)), None),
        (merged.clone(), Some(0)),
        (merged, Some(1)),
    ] {
        let (mut p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &landing).await;
        assert!(!ended(&ctx).await);
        let why = one(&ctx).await.choice.unwrap_err();
        assert!(why.starts_with("landed, waiting for the forge"), "{why}");
        assert!(wait(&p).contains(&why));
        // The row's own head has landed or never will: ask for no review.
        play(&ctx, &m).await;
        play(&ctx, &changed(22)).await;
        assert!(asks(&p).is_empty());
        if let Some(after) = cut {
            p.hub.cut(POOL, after);
            let first = service().handle(&ctx, &states).await;
            assert!(matches!(first, Handled::Stuck(_)), "{first:?}");
        }
        play(&ctx, &states).await;
        assert!(ended(&ctx).await);
        assert_eq!(told(&p, "note.landed").len(), 1);
        let end = decisions(&p, "landed");
        assert_eq!((end.len(), &end[0].body["trigger"]), (1, &json!(20)));
        let calls = p.hub.sent_calls();
        play(&ctx, &landing).await;
        play(&ctx, &states).await;
        assert_eq!(p.hub.sent_calls(), calls);
        assert!(unlanded(&p).is_empty());
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_kept_landing_that_the_merge_contradicts_is_refused_and_told() {
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    play(&ctx, &at(landed(20, Some(12), Some(40)), NEXT)).await;
    play(&ctx, &pull(21, 40, "pull-request-merged")).await;
    assert!(!ended(&ctx).await);
    let why = unlanded(&p);
    assert_eq!(why.len(), 1);
    assert!(why[0].contains("EVT 20") && why[0].contains("another head"));
    // The row says what it waits for now, and the right record ends it.
    let waits = one(&ctx).await.choice.unwrap_err();
    assert!(waits.contains("the lander's record"), "{waits}");
    play(&ctx, &landed(22, Some(12), Some(40))).await;
    assert!(ended(&ctx).await);
    assert_eq!(told(&p, "note.landed").len(), 1);
}

#[tokio::test]
async fn a_second_open_pr_can_state_the_landed_head() {
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    refused(&ctx, &second(pr(20, "opened-with-files", HEAD, Some(12)))).await;
    play(&ctx, &at(landed(21, Some(12), Some(41)), NEXT)).await;
    assert!(!ended(&ctx).await);
    // Two open PRs are refused, unless this one's landing is known.
    play(&ctx, &second(pr(22, "synchronized", NEXT, Some(12)))).await;
    assert!(ended(&ctx).await);
    assert_eq!(told(&p, "note.landed").len(), 1);
}

#[tokio::test]
async fn an_issue_opened_again_while_its_landing_was_kept_starts_anew() {
    for cut in [None, Some(1), Some(2)] {
        let (p, _, ctx, _) = setup_route(19, true, false).await;
        play(&ctx, &at(landed(20, Some(12), Some(40)), NEXT)).await;
        play(&ctx, &issue(21, "issue-closed")).await;
        play(&ctx, &issue(22, "issue-opened")).await;
        assert!(!ended(&ctx).await);
        let merged = at(pull(23, 40, "pull-request-merged"), NEXT);
        if let Some(after) = cut {
            p.hub.cut(POOL, after);
            let first = service().handle(&ctx, &merged).await;
            assert!(matches!(first, Handled::Stuck(_)), "{first:?}");
        }
        play(&ctx, &merged).await;
        assert_eq!(told(&p, "note.landed").len(), 1);
        assert_eq!(decisions(&p, "landed").len(), 1);
        // The new lifetime ends by its own closure.
        assert!(!ended(&ctx).await);
        play(&ctx, &issue(24, "issue-closed")).await;
        assert!(ended(&ctx).await);
        assert_eq!(decisions(&p, "closed").len(), 1);
    }
}

#[tokio::test]
async fn a_pr_proved_before_the_first_one_closed_takes_its_place() {
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    // Two open PRs of one task are refused, so that somebody sees it.
    refused(&ctx, &second(pr(20, "opened-with-files", NEXT, Some(12)))).await;
    refused(&ctx, &second(pr(21, "read", NEXT, Some(12)))).await;
    refused(&ctx, &ready(22, NEXT, Some(41))).await;
    assert_eq!(one(&ctx).await.pr, Some(40));
    play(&ctx, &pull(23, 40, "pull-request-closed")).await;
    let row = one(&ctx).await;
    assert_eq!((row.pr, row.head.as_str()), (Some(41), NEXT));
    assert!(!row.choice.unwrap_err().contains("Ready"));
    play(&ctx, &issue(24, "issue-closed")).await;
    assert!(!ended(&ctx).await);
    play(&ctx, &at(landed(25, Some(12), Some(41)), NEXT)).await;
    assert!(ended(&ctx).await);
    assert_eq!(told(&p, "note.landed").len(), 1);
    assert!(all(&p, "note.closed").is_empty());
}

#[tokio::test]
async fn a_pr_opened_again_keeps_its_task_until_it_closes_or_lands() {
    let events = [
        pull(20, 40, "pull-request-closed"),
        pr(21, "opened", HEAD, None),
    ];
    both_ways(events.clone(), async |p, ctx| {
        play(ctx, &issue(22, "issue-closed")).await;
        assert!(!ended(ctx).await);
        play(ctx, &landed(23, Some(12), Some(40))).await;
        assert!(ended(ctx).await);
        assert_eq!(told(p, "note.landed").len(), 1);
        assert!(all(p, "note.closed").is_empty());
    })
    .await;
    both_ways(events, async |p, ctx| {
        play(ctx, &issue(22, "issue-closed")).await;
        // The first close again is not the close of the reopened PR.
        play(ctx, &pull(20, 40, "pull-request-closed")).await;
        assert!(!ended(ctx).await);
        play(ctx, &pull(23, 40, "pull-request-closed")).await;
        assert!(ended(ctx).await);
        assert_eq!(told(p, "note.closed").len(), 1);
    })
    .await;
}

/// A PR closed with no merge, and then its issue. That is the task's end.
async fn end_closed(ctx: &Ctx) {
    play(ctx, &pull(20, 40, "pull-request-closed")).await;
    play(ctx, &issue(21, "issue-closed")).await;
    assert!(ended(ctx).await);
}

#[tokio::test]
async fn a_landing_after_the_end_is_recorded_and_no_seat_gets_a_second_note() {
    for cut in [None, Some(0), Some(1)] {
        let (mut p, unit, ctx, _) = setup_route(19, true, false).await;
        seats(&p).await;
        end_closed(&ctx).await;
        assert_eq!(told(&p, "note.closed"), sorted(&own()));
        // It was opened again, and merged.
        play(&ctx, &pull(22, 40, "pull-request-merged")).await;
        let landing = landed(23, Some(12), Some(40));
        if let Some(after) = cut {
            p.hub.cut(POOL, after);
            let first = service().handle(&ctx, &landing).await;
            assert!(matches!(first, Handled::Stuck(_)), "{after}: {first:?}");
        }
        play(&ctx, &landing).await;
        play(&ctx, &landing).await;
        play(&ctx, &landed(24, Some(12), Some(77))).await;
        assert!(ended(&ctx).await);
        assert_eq!(told(&p, "note.closed"), sorted(&own()));
        assert!(all(&p, "note.landed").is_empty());
        let (closed, landed) = (decisions(&p, "closed"), decisions(&p, "landed"));
        assert_eq!((closed.len(), landed.len()), (1, 1));
        assert_eq!(landed[0].body["supersedes"], closed[0].env.id);
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

/// An inbox that takes one note and loses its answer.
struct Unsaid;

#[async_trait::async_trait]
impl Notes for Unsaid {
    async fn send(&self, hub: &dyn Hub, seat: &Seat, note: Draft) -> anyhow::Result<u64> {
        Inbox.send(hub, seat, note).await?;
        Err(hgl_ai_kit::HubError::Unreachable {
            url: "memory".into(),
            reason: "lost acknowledgement".into(),
        }
        .into())
    }
}

#[tokio::test]
async fn a_landing_reaches_only_the_seats_that_have_no_note_yet() {
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    seats(&p).await;
    play(&ctx, &pull(20, 40, "pull-request-closed")).await;
    let d = Dispatch {
        notes: Arc::new(Unsaid),
        ..service()
    };
    let cut = d.handle(&ctx, &issue(21, "issue-closed")).await;
    assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
    let first = told(&p, "note.closed");
    assert_eq!(first.len(), 1);
    play(&ctx, &landed(23, Some(12), Some(40))).await;
    assert_eq!(told(&p, "note.closed"), first);
    let mut every = [first, told(&p, "note.landed")].concat();
    every.sort();
    assert_eq!(every, sorted(&own()));
}

#[tokio::test]
async fn a_corrected_end_honors_an_expired_close_kept_by_the_bridge() {
    for active in [false, true] {
        let (p, _, ctx, _) = setup_route(19, true, false).await;
        seats(&p).await;
        play(&ctx, &pull(20, 40, "pull-request-closed")).await;
        let d = Dispatch {
            notes: Arc::new(Unsaid),
            ..service()
        };
        let cut = d.handle(&ctx, &issue(21, "issue-closed")).await;
        assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
        let first = all(&p, "note.closed").pop().unwrap();
        let to = first.env.recipient().unwrap();
        let recipient = to.key().unwrap();
        let key = format!("doc.bridge.seat.{recipient}");
        let host = if serde_json::to_value(&to).unwrap() == worker("impl", "demo", 12) {
            "bridge.host-a"
        } else {
            "bridge.host-b"
        };
        revise(&p, host, &key, |d| {
            if active {
                d["turn"] = json!({"id":"20261220T100000Z-close",
                    "notes":[first.env.id],"ends_task":first.place.seq,
                    "closing_note":first.to_json()});
            } else {
                d["closing"] = json!({"seq":first.place.seq,"note":first.env.id,
                    "at":"20261220T100000Z","message":first.to_json()});
            }
        })
        .await;
        p.hub.remove(&first.place);
        let landed = landed(23, Some(12), Some(40));
        for _ in 0..2 {
            play(&ctx, &landed).await;
        }
        assert!(all(&p, "note.closed").is_empty());
        let mut expected = sorted(&own());
        expected.retain(|seat| *seat != recipient);
        assert_eq!(told(&p, "note.landed"), expected);
        let closed = decisions(&p, "closed");
        let corrected = decisions(&p, "landed");
        assert_eq!(corrected.len(), 1);
        assert_eq!(corrected[0].body["supersedes"], closed[0].env.id);
    }
}

#[tokio::test]
async fn a_landing_after_the_end_still_needs_the_head_that_merged() {
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    end_closed(&ctx).await;
    // The forge has yet to state a merge at this head.
    play(&ctx, &at(landed(23, Some(12), Some(40)), NEXT)).await;
    assert!(decisions(&p, "landed").is_empty());
    let other = "c".repeat(40);
    play(&ctx, &at(landed(24, Some(12), Some(40)), &other)).await;
    play(&ctx, &at(pull(25, 40, "pull-request-merged"), NEXT)).await;
    let said = decisions(&p, "landed");
    assert_eq!(said.len(), 1);
    let about = said[0].env.about.as_ref().unwrap();
    assert_eq!(about.head.as_deref(), Some(NEXT));
}

#[tokio::test]
async fn a_landing_that_names_no_pr_is_not_of_one_that_gave_way() {
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    play(&ctx, &pull(20, 40, "pull-request-closed")).await;
    play(&ctx, &second(pr(21, "opened-with-files", NEXT, Some(12)))).await;
    let wrong = landed(22, Some(12), None);
    play(&ctx, &wrong).await;
    assert!(!ended(&ctx).await);
    play(&ctx, &at(pull(23, 41, "pull-request-merged"), NEXT)).await;
    refused(&ctx, &wrong).await;
    assert!(!ended(&ctx).await);
    play(&ctx, &at(landed(24, Some(12), None), NEXT)).await;
    assert!(ended(&ctx).await);
    assert_eq!(told(&p, "note.landed").len(), 1);
}

#[tokio::test]
async fn a_pr_proved_in_a_delivery_that_was_cut_keeps_its_task() {
    for pull_first in [true, false] {
        let (p, _, ctx, _) = setup_route(19, true, false).await;
        // Its owner is saved, and the task's row is not.
        p.hub.cut(POOL, 0);
        let opened = second(pr(19, "opened-with-files", NEXT, Some(12)));
        let cut = service().handle(&ctx, &opened).await;
        assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
        assert!(
            ctx.hub
                .doc_get("doc.coordinator.pull-owner.demo.12.41")
                .await
                .unwrap()
                .is_some()
        );
        let mut ends = [
            pull(20, 40, "pull-request-closed"),
            issue(21, "issue-closed"),
        ];
        if !pull_first {
            ends.reverse();
        }
        for m in &ends {
            play(&ctx, m).await;
        }
        assert!(!ended(&ctx).await, "{pull_first}");
        assert_eq!(one(&ctx).await.pr, Some(41));
        play(&ctx, &opened).await;
        play(&ctx, &at(landed(25, Some(12), Some(41)), NEXT)).await;
        assert!(ended(&ctx).await);
        assert_eq!(told(&p, "note.landed").len(), 1);
        assert!(all(&p, "note.closed").is_empty());
    }
}

#[tokio::test]
async fn what_becomes_of_an_earlier_pr_takes_no_ready_back() {
    let events = [
        pr(26, "opened", HEAD, None),
        pull(27, 40, "pull-request-closed"),
    ];
    for order in [[0, 1], [1, 0]] {
        let (p, unit, ctx, _) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &pull(20, 40, "pull-request-closed")).await;
        open_second(&ctx).await;
        play(&ctx, &ready(24, HEAD, None)).await;
        for i in order {
            // Until its close is known, two PRs of the task are open.
            if order == [0, 1] && i == 0 {
                refused(&ctx, &events[i]).await;
            } else {
                play(&ctx, &events[i]).await;
            }
            assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 24);
        }
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_bind_shown_by_another_tasks_document_is_not_written() {
    let (p, _, ctx, m) = setup_route(19, true, false).await;
    let request = unanswered(&p, &ctx, &m).await;
    let role = request.body["worker"]["role"].as_str().unwrap();
    // The parts and the bind of #12's worker, in the document of #13's.
    seat(&p, worker(role, "demo", 13), |d| {
        d["seat"]["issue"] = json!(12);
        let mut binding = request.body.clone();
        binding.as_object_mut().unwrap().remove("worker");
        d["bindings"] = json!([binding]);
    })
    .await;
    let d = service();
    let end = landed(20, Some(12), Some(40));
    let (_, ()) = tokio::join!(d.handle(&ctx, &end), async {
        asked(&p, 2).await;
        let fence = all(&p, "req.bridge.bind").pop().unwrap();
        assert_eq!(fence.body["void"], true);
        p.clock.set(fence.env.until.unwrap());
    });
    assert!(ended(&ctx).await);
    assert_eq!(told(&p, "note.landed"), [key(&own()[0])]);
    assert!(decisions(&p, "review").is_empty());
}

#[tokio::test]
async fn the_later_place_says_whether_the_issue_is_closed() {
    // A skipped opening from before the closure cancels nothing.
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    play(&ctx, &issue(20, "issue-closed")).await;
    play(&ctx, &issue(10, "issue-opened")).await;
    play(&ctx, &pull(21, 40, "pull-request-closed")).await;
    assert!(ended(&ctx).await);
    assert_eq!(told(&p, "note.closed").len(), 1);

    // One from after it does, even once the PR's closure has ended the task.
    let (_p, _, ctx, _) = setup_route(19, true, false).await;
    play(&ctx, &issue(20, "issue-closed")).await;
    play(&ctx, &pull(25, 40, "pull-request-closed")).await;
    assert!(ended(&ctx).await);
    play(&ctx, &issue(22, "issue-opened")).await;
    assert!(!ended(&ctx).await);
    play(&ctx, &pull(25, 40, "pull-request-closed")).await;
    play(&ctx, &issue(20, "issue-closed")).await;
    assert!(!ended(&ctx).await);

    // A closure after the end outlasts an opening before it.
    let (_p, _, ctx, _) = setup_route(19, true, false).await;
    play(&ctx, &landed(20, Some(12), Some(40))).await;
    play(&ctx, &issue(35, "issue-closed")).await;
    play(&ctx, &issue(30, "issue-opened")).await;
    assert!(ended(&ctx).await);
    play(&ctx, &issue(36, "issue-opened")).await;
    assert!(!ended(&ctx).await);
}

#[tokio::test]
async fn a_ready_that_names_no_pr_does_not_pass_to_the_next_pr() {
    let old = ready(20, HEAD, None);
    let close = pull(21, 40, "pull-request-closed");
    both_ways([old, close], async |_, ctx| {
        open_second(ctx).await;
        let row = one(ctx).await;
        assert_eq!(row.pr, Some(41));
        assert!(row.choice.unwrap_err().contains("waiting for Ready"));
        play(ctx, &ready(24, HEAD, None)).await;
        assert_eq!(one(ctx).await.choice.unwrap().ready_at, 24);
    })
    .await;
    // One from after the close counts, in either order with it.
    let fresh = ready(24, HEAD, None);
    let close = pull(21, 40, "pull-request-closed");
    both_ways([fresh, close], async |_, ctx| {
        open_second(ctx).await;
        assert_eq!(one(ctx).await.choice.unwrap().ready_at, 24);
    })
    .await;
}

#[tokio::test]
async fn an_opened_task_is_not_charged_for_its_earlier_worker() {
    let (p, unit, ctx, labelled) = setup().await;
    let answering = p.answer_requests(&unit).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(1)
    })
    .await;
    play(&ctx, &labelled).await;
    bridge_wrote(&p, &all(&p, "req.bridge.bind")[0]).await;
    for (seq, kind) in [(20, "issue-closed"), (21, "issue-opened")] {
        let mut m = issue(seq, kind);
        m.env.about = labelled.env.about.clone();
        m.body["number"] = labelled.body["number"].clone();
        play(&ctx, &m).await;
    }
    assert_eq!(told(&p, "note.closed").len(), 1);
    // N is 1, and the bridge has yet to clear the first worker.
    let mut other = next_task(&p, &labelled).await;
    other.place.seq = 22;
    fold(&p, &other).await;
    play(&ctx, &other).await;
    assert_eq!(all(&p, "note.assign").len(), 2);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_send_back_that_is_out_is_recorded_before_the_end() {
    for written in [true, false] {
        let (p, unit, ctx, m) = setup_route(19, true, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        let finding = receipt(&asks(&p)[0], 10, NEON, "findings");
        let point = if written { "inbox-ack" } else { "inbox" };
        sendbacks::stopped(&p, &ctx, &finding, point, 0).await;
        assert!(decisions(&p, "sendback").is_empty());
        let end = landed(20, Some(12), Some(40));
        play(&ctx, &end).await;
        play(&ctx, &end).await;
        play(&ctx, &finding).await;
        let (said, notes) = (decisions(&p, "sendback"), all(&p, "note.sendback"));
        assert_eq!((said.len(), notes.len()), (written.into(), written.into()));
        if written {
            assert_eq!(said[0].body["note"]["id"], json!(notes[0].env.id));
        }
        assert_eq!(decisions(&p, "landed").len(), 1);
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_document_that_names_another_task_shows_no_seat() {
    let (p, _, ctx, _) = setup_route(19, true, false).await;
    seat(&p, worker("debug", "demo", 12), |d| d["issue"] = json!(13)).await;
    seat(&p, worker("test", "demo", 12), |d| d["repo"] = json!("x")).await;
    // The parts of a worker of #12 under the key of #13's.
    seat(&p, worker("review", "demo", 13), |d| {
        d["seat"]["issue"] = json!(12);
        d["issue"] = json!(12);
    })
    .await;
    play(&ctx, &landed(20, Some(12), Some(40))).await;
    assert_eq!(told(&p, "note.landed"), [key(&own()[0])]);
    // Neither does one that a bridge names after the end.
    let mut bound = event("bridge/evt.bridge.seat.v1.examples/ok/bound", 21);
    bound.body["seat"] = worker("debug", "demo", 12);
    play(&ctx, &bound).await;
    assert_eq!(told(&p, "note.landed").len(), 1);
}

#[tokio::test]
async fn an_end_with_nobody_to_tell_is_recorded_once() {
    let (p, _, ctx, labelled) = setup().await;
    let request = unanswered(&p, &ctx, &labelled).await;
    let mut close = issue(20, "issue-closed");
    close.env.about = labelled.env.about.clone();
    close.body["number"] = labelled.body["number"].clone();
    let d = service();
    let (outcome, ()) = tokio::join!(d.handle(&ctx, &close), async {
        asked(&p, 2).await;
        let fence = all(&p, "req.bridge.bind").pop().unwrap();
        seat(&p, request.body["worker"].clone(), |d| {
            d["bindings"] = json!([]);
            d["voided"] = json!([request.body["number"]]);
        })
        .await;
        p.clock.set(fence.env.until.unwrap());
    });
    assert_eq!(outcome, Handled::Done);
    play(&ctx, &close).await;
    assert_eq!(decisions(&p, "closed").len(), 1);
    assert!(all(&p, "note.closed").is_empty());
}

/// The landing at 20 waits for the forge, and PR 41 is first seen after it.
/// When the merge comes says nothing of whose PR that is.
#[tokio::test]
async fn a_pr_from_after_a_kept_landing_is_of_the_next_lifetime() {
    for opened_first in [true, false] {
        let (p, _, ctx, _) = setup_route(19, true, false).await;
        play(&ctx, &at(landed(20, Some(12), Some(40)), NEXT)).await;
        refused(&ctx, &second(pr(25, "opened-with-files", HEAD, Some(12)))).await;
        let mut ends = [
            issue(30, "issue-opened"),
            at(pull(31, 40, "pull-request-merged"), NEXT),
        ];
        if !opened_first {
            ends.reverse();
        }
        for m in &ends {
            play(&ctx, m).await;
        }
        assert_eq!(told(&p, "note.landed").len(), 1);
        assert!(!ended(&ctx).await);
        play(&ctx, &second(pr(32, "read", HEAD, Some(12)))).await;
        assert_eq!(one(&ctx).await.pr, Some(41), "{opened_first}");
        play(&ctx, &landed(33, Some(12), Some(41))).await;
        assert!(ended(&ctx).await);
        assert_eq!(told(&p, "note.landed").len(), 2);
    }
}

/// The merge ends one lifetime and begins the next in one delivery.
#[tokio::test]
async fn an_end_that_a_reopening_hides_still_gives_its_room() {
    let (p, unit, ctx, m) = crate::room::full().await;
    let answering = p.answer_requests(&unit).await;
    let first = m.body["number"].as_u64().unwrap();
    let own = |mut m: Message| {
        let about = m.env.about.as_mut().unwrap();
        about.repo = Some("hgl-ai".into());
        about.issue = about.issue.map(|_| first);
        if m.body.get("number").is_some() {
            m.body["number"] = json!(first);
        }
        m
    };
    play(&ctx, &own(pr(10, "opened-with-files", HEAD, Some(12)))).await;
    play(&ctx, &own(at(landed(20, Some(12), Some(40)), NEXT))).await;
    play(&ctx, &own(issue(21, "issue-closed"))).await;
    play(&ctx, &own(issue(22, "issue-opened"))).await;
    assert_eq!(crate::room::assigned(&p), [first]);
    let merged = own(at(pull(23, 40, "pull-request-merged"), NEXT));
    for _ in 0..2 {
        play(&ctx, &merged).await;
        assert_eq!(crate::room::assigned(&p), [first, 77]);
    }
    assert!(answering.findings().is_empty());
}

/// The next event of the task finishes the reading of its new lifetime, and
/// is refused for itself.
#[tokio::test]
async fn a_refused_landing_that_finishes_a_new_lifetime_gives_its_room() {
    let mut given = 0;
    for after in 0.. {
        let (p, unit, ctx, m) = crate::room::full().await;
        let answering = p.answer_requests(&unit).await;
        let first = m.body["number"].as_u64().unwrap();
        let own = |mut m: Message| {
            let about = m.env.about.as_mut().unwrap();
            about.repo = Some("hgl-ai".into());
            about.issue = about.issue.map(|_| first);
            if m.body.get("number").is_some() {
                m.body["number"] = json!(first);
            }
            m
        };
        play(&ctx, &own(pr(10, "opened-with-files", HEAD, Some(12)))).await;
        play(&ctx, &own(at(landed(20, Some(12), Some(40)), NEXT))).await;
        play(&ctx, &own(issue(21, "issue-closed"))).await;
        play(&ctx, &own(issue(22, "issue-opened"))).await;
        let next = second(pr(24, "opened-with-files", HEAD, Some(12)));
        refused(&ctx, &own(next)).await;
        let merged = own(at(pull(25, 40, "pull-request-merged"), NEXT));
        p.hub.cut(POOL, after);
        if service().handle(&ctx, &merged).await == Handled::Done {
            break;
        }
        // The cut can also come once the merge itself has given the room.
        let before = crate::room::assigned(&p);
        // Neither PR of the task is 77.
        let other = own(landed(26, Some(12), Some(77)));
        let outcome = service().handle(&ctx, &other).await;
        assert!(
            !matches!(outcome, Handled::Stuck(_)),
            "{after}: {outcome:?}"
        );
        // An ended row takes it without a word, and begins the lifetime.
        let was_refused = matches!(outcome, Handled::Refused(_));
        let now = crate::room::assigned(&p);
        given += usize::from(was_refused && before == [first] && now == [first, 77]);
        play(&ctx, &merged).await;
        assert_eq!(crate::room::assigned(&p), [first, 77], "{after}");
        assert!(answering.findings().is_empty());
    }
    assert!(given >= 1, "no refused landing finished the reading");
}

#[tokio::test]
async fn closing_without_a_pr_does_not_need_another_tasks_comparison() {
    let (p, _, ctx) = coding().await;
    // A pre-index stage with the owner inline and a lost comparison part.
    revise(&p, "coordinator", "doc.coordinator.pull.demo.40", |stage| {
        stage["issue"] = json!(13);
        stage["pull"]["files"] = Value::Null;
        *stage = json!({"inline":stage,"parts":[],
            "comparisons":["doc.coordinator.evidence.missing.0.part"]});
    })
    .await;
    // A losing claim by #12 left a candidate before #13 won the CAS.
    ctx.hub
        .doc_create("doc.coordinator.pull-owner.demo.12.40", json!(true))
        .await
        .unwrap();
    play(&ctx, &issue(21, "issue-closed")).await;
    assert!(ended(&ctx).await);
    assert!(
        ctx.hub
            .doc_get("doc.coordinator.pull-owner.demo.13.40")
            .await
            .unwrap()
            .is_some()
    );
}
