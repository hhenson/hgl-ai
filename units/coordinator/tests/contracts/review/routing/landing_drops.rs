//! An operator's drop holds for its head, whenever it comes (#3308) and
//! whichever ask it ends (#3310).
use super::*;
use hgl_ai_kit::Clock;
use std::sync::Mutex;

/// The lander behind the kit's own request service: what it was given.
#[derive(Clone, Default)]
struct Lander(Arc<Mutex<Vec<String>>>);

#[async_trait::async_trait]
impl Unit for Lander {
    async fn request(&self, _: &Ctx, m: &Message) -> Reply {
        self.0.lock().unwrap().push(m.env.id.clone());
        Reply::accepted()
    }
}

impl Lander {
    /// Up until it has settled this many requests.
    async fn takes(&self, p: &Player, n: usize) {
        let mut up = Service::new("lander", "v1", p.connect("lander"))
            .boot(p.clock.now(), None)
            .started(p.clock.now())
            .start(self.clone())
            .await
            .unwrap();
        up.wait(|s| s.settled.len() == n).await;
        up.stop().await.unwrap();
    }
}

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
/// The lander's record of an attempt of this entry that was set aside: its
/// state before that, and what the operator said became of it.
fn aside(seq: u64, request: &str, state: &str, outcome: Option<&str>) -> Message {
    let mut m = drop_of(seq, request, Some(12));
    m.body["way"] = json!("set-aside");
    for (name, id) in [("attempt", "n-1"), ("was", "r-1"), ("receiver", "r-2")] {
        m.body["item"][name] = json!(id);
    }
    m.body["item"]["at"] = json!(2);
    m.body["before"]["revision"] = json!(2);
    m.body["before"]["under_way"] = json!(true);
    m.body["after"] = json!({"attempt":"n-1","was":"r-1","receiver":"r-2","merge":MAIN,
        "state":state,"main":"main does not hold","outcome":outcome});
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
    let missed = || aside(43, "console-ask", "Dispatched", Some("missed"));
    let over = || aside(43, "console-ask", "Missed", None);
    let mut bare = gone(43);
    bare.body.as_object_mut().unwrap().remove("before");
    for (events, leaves) in [
        (vec![said(), gone(43)], true),
        // No status ever names the entry.
        (vec![gone(43)], true),
        (vec![bare], true),
        // The older status comes after the drop.
        (vec![gone(43), said()], true),
        // Its attempt was set aside, and had not landed.
        (vec![missed()], true),
        (vec![said(), over()], true),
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
        p.clock.advance(RETRY);
        for m in [status(46, MAIN), ready(48, HEAD, Some(40)), changed(49)] {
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

/// The head is left, and pushed again.
fn back() -> Vec<Message> {
    let mut push = pr(13, "synchronized-with-files", HEAD, Some(12));
    push.body["whole"] = json!(true);
    push.body["push"] = json!(13);
    vec![
        pr(10, "read", NEXT, Some(12)),
        push,
        pr(14, "read", HEAD, Some(12)),
        pr(15, "unlabelled", HEAD, None),
    ]
}

#[tokio::test]
async fn a_drop_counts_only_for_its_own_task_and_visit() {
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

#[tokio::test]
async fn a_late_reply_to_an_earlier_try_makes_no_second_ask() {
    for (told_first, listed) in [(false, false), (false, true), (true, false)] {
        // The first try gets no answer until its time is over.
        let (mut p, unit, ctx, m) = unanswered().await;
        let first = asked(&p)[0].env.id.clone();
        let lander = Lander::default();
        p.clock.advance(chrono::Duration::hours(1));
        lander.takes(&p, 1).await;
        let late = p.reply(&first).unwrap();
        assert_eq!(late.body["reason"], "late: received after its until");
        assert!(lander.0.lock().unwrap().is_empty());

        // The hub no longer knows the id, and still has the late reply. The
        // retry is a new message that the lander has not seen yet.
        p.clock.advance(chrono::Duration::minutes(23 * 60 + 10));
        give(&keeping(&ctx, late), &m).await;
        assert_eq!(asked(&p).len(), 2);
        lander.takes(&p, 1).await;
        assert_eq!(*lander.0.lock().unwrap(), std::slice::from_ref(&first));
        if listed {
            queue(&p, asked(&p).last()).await;
            give(&ctx, &changed(8)).await;
        }

        // An operator drops it. Its event comes before or after our retry.
        queue(&p, None).await;
        let drop = on_34(drop_of(9, &first, Some(12)));
        if told_first {
            give(&ctx, &drop).await;
        }
        let answering = p.answer_requests(&unit).await;
        give(&ctx, &m).await;
        give(&ctx, &changed(10)).await;
        give(&ctx, &drop).await;
        for m in [m, changed(11), ready(12, HEAD, Some(34))] {
            give(&ctx, &m).await;
        }
        assert!(asked(&p).iter().all(|a| a.env.id == first), "{told_first}");
        assert_eq!(state(&ctx).await, "Dropped");
        assert_eq!((decisions(&p, "land").len(), parked(&p).len()), (1, 1));
        assert!(answering.findings().is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_drop_that_our_own_ask_overtook_holds_and_goes_to_the_controller() {
    for (known, again) in [(true, true), (true, false), (false, false)] {
        // Our ask is in the queue when an earlier entry's drop comes.
        let (mut p, unit, ctx, _a) = queued(carries).await;
        let ours = asked(&p)[0].env.id.clone();
        if known {
            give(&ctx, &changed(42)).await;
        }
        give(&ctx, &drop_of(43, "console-ask", Some(12))).await;
        give(&ctx, &changed(44)).await;
        let said = decisions(&p, "escalate");
        assert_eq!(said.len(), 1, "{known}");
        assert!(said[0].body["reason"].as_str().unwrap().contains(&ours));
        assert_eq!((state(&ctx).await, parked(&p).len()), (json!("Queued"), 0));
        // However it leaves, nothing more is asked for this head.
        queue(&p, None).await;
        let end = if again {
            drop_of(45, &ours, Some(12))
        } else {
            names(refusal(45, "unresolved", "BLOCKED", false), &ours)
        };
        for m in [end, ready(46, HEAD, Some(40)), changed(47)] {
            give(&ctx, &m).await;
        }
        assert_eq!((asked(&p).len(), parked(&p).len()), (1, 1), "{again}");
        assert_eq!(state(&ctx).await, "Dropped");
        keeps_contracts(&mut p, &unit);
    }
}

/// Our request on issue 12's pull request, still without a known answer, and
/// a status of the entry that it makes.
async fn on_its_way() -> (Player, UnitToml, Ctx, Message, impl Fn(u64) -> Message) {
    let (p, unit, ctx, m) = unanswered().await;
    let ours = asked(&p)[0].env.id.clone();
    let said = move |seq| {
        let mut said = on_34(names(status(seq, MAIN), &ours));
        said.body["pr"] = json!(34);
        said
    };
    (p, unit, ctx, m, said)
}

/// The lander takes our request after the drop is on record here (#3384).
#[tokio::test]
async fn our_own_ask_that_comes_alive_after_the_drop_goes_to_the_controller() {
    for (told_first, again) in [(true, true), (true, false), (false, true)] {
        let (mut p, unit, ctx, m, said) = on_its_way().await;
        let ours = asked(&p)[0].clone();
        give(&ctx, &on_34(drop_of(8, "their-ask", Some(12)))).await;
        assert_eq!((state(&ctx).await, parked(&p).len()), (json!("Dropped"), 1));
        assert!(decisions(&p, "escalate").is_empty());
        // The queue shows it at the next event, whichever that is.
        queue(&p, Some(&ours)).await;
        let first = if told_first { said(9) } else { changed(9) };
        for m in [first, said(10), changed(11), m] {
            give(&ctx, &m).await;
        }
        let told = decisions(&p, "escalate");
        assert_eq!(told.len(), 1, "{told_first}");
        let why = told[0].body["reason"].as_str().unwrap();
        assert!(why.contains(&ours.env.id), "{why}");
        assert_eq!(state(&ctx).await, "Queued");
        // However it leaves, the drop still holds for this head.
        queue(&p, None).await;
        let end = if again {
            on_34(drop_of(12, &ours.env.id, Some(12)))
        } else {
            let mut end = on_34(names(
                refusal(12, "unresolved", "BLOCKED", false),
                &ours.env.id,
            ));
            end.body["pr"] = json!(34);
            end
        };
        for m in [end, said(13), ready(14, HEAD, Some(34)), changed(15)] {
            give(&ctx, &m).await;
        }
        assert_eq!(state(&ctx).await, "Dropped", "{again}");
        assert_eq!((asked(&p).len(), decisions(&p, "land").len()), (1, 1));
        // A refusal by the lander is told as any other.
        let told = decisions(&p, "escalate").len();
        assert_eq!(told, 1 + usize::from(!again));
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_cut_after_our_ask_comes_alive_still_tells_the_controller_once() {
    let mut cuts = 0;
    for point in ["doc.coordinator.pool", "evt.coordinator.decision"] {
        for after in 0.. {
            let (mut p, unit, ctx, _, said) = on_its_way().await;
            give(&ctx, &on_34(drop_of(8, "their-ask", Some(12)))).await;
            queue(&p, asked(&p).first()).await;
            p.hub.cut(point, after);
            if lands().handle(&ctx, &said(9)).await == Handled::Done {
                break;
            }
            // A new process gets the delivery again.
            for m in [said(9), said(9), changed(10)] {
                give(&ctx, &m).await;
            }
            assert_eq!(decisions(&p, "escalate").len(), 1, "{point} {after}");
            assert_eq!((state(&ctx).await, asked(&p).len()), (json!("Queued"), 1));
            keeps_contracts(&mut p, &unit);
            cuts += 1;
        }
    }
    assert!(cuts >= 2, "{cuts}");
}

#[tokio::test]
async fn an_entry_of_the_operator_after_the_drop_is_followed_and_not_told() {
    let (mut p, unit, ctx, _, _) = on_its_way().await;
    give(&ctx, &on_34(drop_of(8, "their-ask", Some(12)))).await;
    let mut theirs = asked(&p)[0].clone();
    theirs.env.id = "second-ask".into();
    queue(&p, Some(&theirs)).await;
    give(&ctx, &changed(9)).await;
    let land = standing(&ctx).await["routing"]["land"].clone();
    assert_eq!(
        (&land["state"], &land["entry"]),
        (&json!("Queued"), &json!("second-ask"))
    );
    assert!(decisions(&p, "escalate").is_empty());
    queue(&p, None).await;
    give(&ctx, &on_34(drop_of(10, "second-ask", Some(12)))).await;
    give(&ctx, &changed(11)).await;
    assert_eq!((state(&ctx).await, asked(&p).len()), (json!("Dropped"), 1));
    keeps_contracts(&mut p, &unit);
}

/// The lander refuses our request for a drop that was not told here yet.
#[tokio::test]
async fn a_drop_ends_a_step_that_the_lander_refused_for_it() {
    let (mut p, unit, ctx, m) = issue_12().await;
    let why = "an operator dropped this head";
    p.fixtures = p.fixtures.reply("req.lander.land.v1", Reply::refused(why));
    let _answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    assert!(state(&ctx).await["Denied"].is_object());
    give(&ctx, &on_34(drop_of(8, "their-ask", Some(12)))).await;
    // No new evidence has to come first.
    assert_eq!((state(&ctx).await, parked(&p).len()), (json!("Dropped"), 1));
    for m in [changed(9), ready(10, HEAD, Some(34))] {
        give(&ctx, &m).await;
    }
    assert_eq!((state(&ctx).await, parked(&p).len()), (json!("Dropped"), 1));
    assert_eq!(asked(&p).len(), 1);
    keeps_contracts(&mut p, &unit);
}

/// Issue 12's ask for pull request 34, which the lander took and lists.
async fn in_queue() -> (Player, UnitToml, Ctx, Answering, String) {
    let (p, unit, ctx, m) = issue_12().await;
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let ours = asked(&p)[0].clone();
    queue(&p, Some(&ours)).await;
    give(&ctx, &changed(8)).await;
    assert_eq!(state(&ctx).await, "Queued");
    (p, unit, ctx, answering, ours.env.id)
}

#[tokio::test]
async fn an_attempt_set_aside_and_not_landed_ends_its_ask() {
    for (was, outcome) in [("Dispatched", Some("missed")), ("Missed", None)] {
        let (mut p, unit, ctx, _a, ours) = in_queue().await;
        queue(&p, None).await;
        let gone = on_34(aside(9, &ours, was, outcome));
        for m in [&gone, &gone, &changed(10), &ready(11, HEAD, Some(34))] {
            give(&ctx, m).await;
        }
        assert_eq!(state(&ctx).await, "Dropped", "{was}");
        assert_eq!((asked(&p).len(), parked(&p).len()), (1, 1), "{was}");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn an_attempt_set_aside_that_landed_is_no_drop() {
    for (was, outcome) in [("Dispatched", Some("landed")), ("Finished", None)] {
        let (mut p, unit, ctx, _a, ours) = in_queue().await;
        queue(&p, None).await;
        give(&ctx, &on_34(aside(9, &ours, was, outcome))).await;
        give(&ctx, &changed(10)).await;
        assert_eq!(state(&ctx).await, "Queued", "{was}");
        give(&ctx, &on_34(landed(11))).await;
        let row = standing(&ctx).await;
        assert_eq!(row["routing"]["land"]["state"], json!({"Landed":11}));
        assert_eq!(row["work"]["ended"], true);
        assert_eq!((asked(&p).len(), parked(&p).len()), (1, 0), "{was}");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_set_aside_that_takes_out_no_ask_changes_nothing() {
    for refused in [true, false] {
        let (mut p, unit, ctx, _a, ours) = in_queue().await;
        let m = if refused {
            let mut m = on_34(aside(9, &ours, "Dispatched", None));
            m.body["outcome"] = json!("refused");
            m.body["refusal"] = json!("the forge does not have that receiver now");
            let body = m.body.as_object_mut().unwrap();
            body.remove("before");
            body.remove("after");
            m
        } else {
            // The attempt was of the operator's own `merge`.
            let mut m = aside(9, "merge-1", "Dispatched", Some("missed"));
            m.body["item"]["at"] = json!(1);
            m.body["before"]["revision"] = json!(1);
            on_34(m)
        };
        give(&ctx, &m).await;
        give(&ctx, &changed(10)).await;
        assert_eq!(state(&ctx).await, "Queued", "{refused}");
        assert_eq!((asked(&p).len(), parked(&p).len()), (1, 0), "{refused}");
        assert!(decisions(&p, "escalate").is_empty(), "{refused}");
        keeps_contracts(&mut p, &unit);
    }
}

/// The ask of an attempt that missed can have been refused since.
#[tokio::test]
async fn a_refusal_counts_and_not_the_set_aside_of_its_attempt() {
    for refused_first in [true, false] {
        let (mut p, unit, ctx, _a, ours) = in_queue().await;
        queue(&p, None).await;
        let (no, gone) = if refused_first { (9, 10) } else { (10, 9) };
        let mut no = on_34(names(refusal(no, "unresolved", "BLOCKED", false), &ours));
        no.body["pr"] = json!(34);
        let mut events = [no, on_34(aside(gone, &ours, "Missed", None))];
        events.sort_by_key(|m| m.place.seq);
        for m in &events {
            give(&ctx, m).await;
        }
        give(&ctx, &changed(11)).await;
        let found = state(&ctx).await;
        assert!(found["Refused"].is_object(), "{refused_first} {found}");
        assert!(!refused_first || parked(&p).is_empty());
        keeps_contracts(&mut p, &unit);
    }
}

/// The step ends by the set-aside of an entry that it never stood in.
#[tokio::test]
async fn a_refusal_counts_after_a_set_aside_that_came_before_the_step() {
    let (mut p, unit, ctx, _a) = console_asked().await;
    queue(&p, None).await;
    give(&ctx, &aside(43, "console-ask", "Missed", None)).await;
    give(&ctx, &arch(45, HEAD)).await;
    assert_eq!((state(&ctx).await, parked(&p).len()), (json!("Dropped"), 1));
    let no = refusal(46, "unresolved", "BLOCKED", false);
    give(&ctx, &names(no, "console-ask")).await;
    give(&ctx, &changed(47)).await;
    let found = state(&ctx).await;
    assert!(found["Refused"].is_object(), "{found}");
    assert_eq!((asked(&p).len(), parked(&p).len()), (0, 1));
    keeps_contracts(&mut p, &unit);
}

/// The lander sets its last attempt aside also where the ask is long gone.
#[tokio::test]
async fn a_set_aside_of_an_earlier_visits_attempt_leaves_the_new_ask() {
    for dropped in [false, true] {
        let (mut p, unit, ctx, _a, first) = in_queue().await;
        queue(&p, None).await;
        if dropped {
            give(&ctx, &on_34(drop_of(9, &first, Some(12)))).await;
        }
        for m in back() {
            give(&ctx, &on_34(m)).await;
        }
        give(&ctx, &ready(17, HEAD, Some(34))).await;
        assert_eq!(asked(&p).len(), 2, "{dropped}");
        let second = asked(&p)[1].clone();
        assert_ne!(second.env.id, first);
        queue(&p, Some(&second)).await;
        give(&ctx, &changed(18)).await;
        let before = (parked(&p).len(), decisions(&p, "escalate").len());
        give(&ctx, &on_34(aside(19, &first, "Missed", None))).await;
        give(&ctx, &changed(20)).await;
        let after = (parked(&p).len(), decisions(&p, "escalate").len());
        assert_eq!((state(&ctx).await, after), (json!("Queued"), before));
        assert_eq!(asked(&p).len(), 2, "{dropped}");
        keeps_contracts(&mut p, &unit);
    }
}
