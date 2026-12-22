//! An operator's drop holds for its head, whenever it comes (#3308).
use super::*;

/// The lander's record of the drop of this entry, asked for that task.
fn drop_of(seq: u64, request: &str, issue: Option<u64>) -> Message {
    let mut m = names(dropped(seq), request);
    let mut entry = json!({"repo":"demo","pr":40,"head":HEAD,"request":request,
        "asked_at":"20261222T090000Z","revision":1});
    if let Some(n) = issue {
        entry["issue"] = json!(n);
    }
    m.body["before"] = entry;
    m.body["after"] = Value::Null;
    m
}
fn parked(p: &Player) -> Vec<Message> {
    let mut found = decisions(p, "park");
    found.retain(|d| d.body["rule"] == "land-dropped");
    found
}
async fn state(ctx: &Ctx) -> Value {
    standing(ctx).await["routing"]["land"]["state"].clone()
}
/// The same entry as the console's, under another request.
async fn asked_again(p: &Player, request: &str) {
    let mut theirs = arch(1, HEAD);
    theirs.env.id = request.into();
    theirs.env.about = status(1, MAIN).env.about;
    theirs.env.about.as_mut().unwrap().issue = Some(12);
    queue(p, Some(&theirs)).await;
}

#[tokio::test]
async fn a_drop_before_the_signoff_holds_until_a_new_head() {
    let said = || names(status(42, MAIN), "console-ask");
    let gone = |seq| drop_of(seq, "console-ask", Some(12));
    let mut bare = gone(43);
    bare.body.as_object_mut().unwrap().remove("before");
    for (events, leaves) in [
        (vec![said(), gone(43)], true),
        // No status ever names the entry.
        (vec![gone(43)], true),
        (vec![bare], true),
        // The older status comes after the drop.
        (vec![gone(43), said()], true),
        // Its push is not settled, so the lander still lists it.
        (vec![said(), gone(43)], false),
    ] {
        let (mut p, unit, ctx, _a) = console_asked().await;
        if leaves {
            queue(&p, None).await;
        }
        for m in events.iter().chain(&events) {
            give(&ctx, m).await;
        }
        assert!(parked(&p).is_empty());
        let signed = arch(45, HEAD);
        for m in [&signed, &signed, &events[0]] {
            give(&ctx, m).await;
        }
        queue(&p, None).await;
        for m in [
            status(46, MAIN),
            stall(47),
            ready(48, HEAD, Some(40)),
            changed(49),
        ] {
            give(&ctx, &m).await;
        }
        assert_eq!(asked(&p).len(), 0);
        assert_eq!(decisions(&p, "land").len(), 0);
        assert_eq!(parked(&p).len(), 1);
        assert_eq!(state(&ctx).await, "Dropped");
        push(&ctx, 50).await;
        give(&ctx, &arch(60, NEXT)).await;
        // Every review that the policy asks for at the new head comes in clean.
        for (note, seq) in (1..).zip(61..65) {
            let Some(note) = asks(&p).get(note).cloned() else {
                break;
            };
            assert_eq!(on(&note).2.as_deref(), Some(NEXT));
            let step = decisions(&p, "review").pop().unwrap();
            let model = step.body["binding"]["model"].as_str().unwrap();
            give(&ctx, &receipt(&note, seq, model, "clean")).await;
        }
        assert_eq!(asked(&p).len(), 1);
        assert_eq!(on(&asked(&p)[0]).2.as_deref(), Some(NEXT));
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_cut_after_an_early_drop_asks_for_nothing() {
    let mut cuts = 0;
    for point in ["doc.coordinator.pool", "evt.coordinator.decision"] {
        for at_drop in [true, false] {
            for after in 0.. {
                let (mut p, unit, ctx, _a) = console_asked().await;
                queue(&p, None).await;
                let (drop, signed) = (drop_of(43, "console-ask", Some(12)), arch(45, HEAD));
                if !at_drop {
                    give(&ctx, &drop).await;
                }
                p.hub.cut(point, after);
                let cut = if at_drop { &drop } else { &signed };
                if lands().handle(&ctx, cut).await == Handled::Done {
                    break;
                }
                // A new process gets the delivery again.
                for m in [&drop, &signed, &signed] {
                    give(&ctx, m).await;
                }
                assert_eq!((asked(&p).len(), parked(&p).len()), (0, 1));
                keeps_contracts(&mut p, &unit);
                cuts += 1;
            }
        }
    }
    assert!(cuts >= 4, "{cuts}");
}

/// The same for issue 12's pull request 34.
fn on_34(mut m: Message) -> Message {
    if m.env.kind == "evt.lander.override" {
        for part in ["item", "before"] {
            m.body[part]["pr"] = json!(34);
        }
    } else if let Some(about) = &mut m.env.about {
        about.pr = Some(34);
    }
    m
}

#[tokio::test]
async fn a_drop_counts_only_for_its_own_task_and_visit() {
    let push = |seq| {
        let mut m = pr(seq, "synchronized-with-files", HEAD, Some(12));
        m.body["whole"] = json!(true);
        m.body["push"] = json!(seq);
        m
    };
    let back = || {
        vec![
            pr(10, "read", NEXT, Some(12)),
            push(13),
            pr(14, "read", HEAD, Some(12)),
            pr(15, "unlabelled", HEAD, None),
        ]
    };
    for (seq, issue, returns, holds) in [
        (7, Some(12), false, true),
        (7, Some(13), false, false),
        // The lander names no issue where the PR is its own task.
        (7, None, false, false),
        // The head was left and pushed again since.
        (7, Some(12), true, false),
        (16, Some(12), true, true),
    ] {
        let (mut p, unit, ctx, _) = issue_12().await;
        let _a = p.answer_requests(&unit).await;
        let mut events = vec![drop_of(seq, "their-ask", issue)];
        if returns {
            events.extend(back());
            events.sort_by_key(|m| m.place.seq);
        }
        events.push(ready(17, HEAD, Some(34)));
        for m in events {
            give(&ctx, &on_34(m)).await;
        }
        let found = (asked(&p).len(), parked(&p).len());
        let want = if holds { (0, 1) } else { (1, 0) };
        assert_eq!(found, want, "{seq} {issue:?} {returns}");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_drop_before_its_pull_request_is_known_is_kept() {
    for (issue, want) in [(Some(12), (0, 1)), (Some(13), (1, 0))] {
        let (mut p, unit, ctx) = prepared().await;
        let _a = p.answer_requests(&unit).await;
        for m in [
            drop_of(3, "their-ask", issue),
            pr(4, "unlabelled", HEAD, None),
            pr(5, "opened-with-files", HEAD, Some(12)),
            pr(6, "read", HEAD, None),
            ready(7, HEAD, Some(34)),
            changed(8),
        ] {
            give(&ctx, &on_34(m)).await;
        }
        let found = (asked(&p).len(), parked(&p).len());
        assert_eq!(found, want, "{issue:?}");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_drop_ends_a_step_that_has_not_seen_its_entry() {
    for taken in [false, true] {
        let (mut p, unit, ctx, m) = if taken {
            // The lander took the request, and nothing was listed after it.
            let (p, unit, ctx, m) = issue_12().await;
            let answering = p.answer_requests(&unit).await;
            give(&ctx, &m).await;
            assert_eq!(state(&ctx).await, "Queued");
            drop(answering);
            (p, unit, ctx, m)
        } else {
            unanswered().await
        };
        let sent = asked(&p).len();
        give(&ctx, &on_34(drop_of(8, "their-ask", Some(12)))).await;
        for m in [m, changed(9), ready(10, HEAD, Some(34))] {
            give(&ctx, &m).await;
        }
        assert_eq!((asked(&p).len(), parked(&p).len()), (sent, 1), "{taken}");
        let steps = decisions(&p, "land");
        assert_eq!(steps.len(), 1);
        assert_eq!(
            parked(&p)[0].body["supersedes"],
            json!(steps[0].env.id),
            "{taken}"
        );
        assert_eq!(state(&ctx).await, "Dropped");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn an_entry_made_after_the_drop_stands_and_is_never_renewed_here() {
    let (mut p, unit, ctx, _a) = console_asked().await;
    give(&ctx, &drop_of(43, "console-ask", Some(12))).await;
    asked_again(&p, "second-ask").await;
    give(&ctx, &arch(45, HEAD)).await;
    let land = standing(&ctx).await["routing"]["land"].clone();
    assert_eq!(
        (&land["state"], &land["entry"]),
        (&json!("Queued"), &json!("second-ask"))
    );
    assert!(parked(&p).is_empty());
    queue(&p, None).await;
    let no = refusal(46, "unresolved", "BLOCKED", false);
    give(&ctx, &names(no, "second-ask")).await;
    give(&ctx, &ready(47, HEAD, Some(40))).await;
    give(&ctx, &changed(48)).await;
    assert_eq!((asked(&p).len(), parked(&p).len()), (0, 1));
    let step = &decisions(&p, "land")[0].env.id;
    assert_eq!(parked(&p)[0].body["supersedes"], json!(step));
    keeps_contracts(&mut p, &unit);
}
