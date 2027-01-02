//! Play each event through a fresh coordinator over the same hub.
use super::*;
use hgl_ai_coordinator::{Bar, ReviewDecision, Risk};
use hgl_ai_kit::testing::player::Answering;

const HEAD: &str = "0e9d8c7b6a5f4e3d2c1b0a99887766554433221f";
const NEXT: &str = "7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c2d1e0f9a8b";

fn service() -> Dispatch {
    let gate = json!({"review_receipt":false,"tiers":{"3":{"review_receipt":true}},
        "tier3_paths":["sensitive/"],"owner_bar":true,"signoff_paths":["design/"],
        "units":{"repository":{"verdicts":["linux-x86_64"]}}});
    let landing = serde_json::from_value(
        json!({"github":{"gate":{"demo":gate,"other":gate}},"landing":{"overriders":[]}}),
    )
    .unwrap();
    Dispatch {
        landing,
        ..dispatch()
    }
}

fn event(path: &str, seq: u64) -> Message {
    let input = example(&format!("{path}.json"));
    let mut m =
        Message::decode(&serde_json::to_vec(&input).unwrap(), Place::new("EVT", seq)).unwrap();
    m.env.id = format!("event-{seq}");
    m
}

fn ready(seq: u64, head: &str, pr: Option<u64>) -> Message {
    let mut m = event("roles/evt.roles.ready.v1.examples/ok/ready", seq);
    let a = m.env.about.as_mut().unwrap();
    a.head = Some(head.into());
    a.pr = pr;
    m.body = json!({"text":"Ready: unrelated prose #900","ready_authors":{"task":{"repo":"demo","issue":12},"families":["wrong"]}});
    m
}

/// A Ready as the pin updater's bridge sends it: no account and no model.
fn pin_updater_ready(seq: u64, head: &str, pr: Option<u64>) -> Message {
    let mut m = ready(seq, head, pr);
    m.env.seat = None;
    m.env.seat_parts = Some(
        serde_json::from_value(json!({"kind":"worker","role":"pin","repo":"demo","issue":12}))
            .unwrap(),
    );
    m.env.role = Some("pin-updater".into());
    m.body = json!({"text":"[pin-updater] Ready for demo#12."});
    m
}

fn pr(seq: u64, kind: &str, head: &str, issue: Option<u64>) -> Message {
    let mut m = event(&format!("forge/evt.forge.pr.v1.examples/ok/{kind}"), seq);
    let a = m.env.about.as_mut().unwrap();
    a.repo = Some("demo".into());
    a.pr = Some(40);
    a.issue = issue;
    a.head = Some(head.into());
    m
}

fn writer(seq: u64) -> Message {
    let mut m = event("bridge/evt.bridge.turn.v2.examples/ok/ended", seq);
    m.body["family"] = json!("one");
    m.body["model"] = json!("model-a");
    m
}

async fn play(ctx: &Ctx, m: &Message) {
    assert_eq!(
        service().handle(ctx, m).await,
        Handled::Done,
        "{} {}",
        m.env.kind,
        m.place.seq
    );
    assert_tasks_covered(ctx).await;
}

/// Like [`play`], for a delivery after a test advances the clock past an existing
/// wait's alarm deadline (e.g. a 24h reminder tick). Still verifies every open
/// task has exactly one `wait.v1` record.
async fn play_aged(ctx: &Ctx, m: &Message) {
    assert_eq!(
        service().handle(ctx, m).await,
        Handled::Done,
        "{} {}",
        m.env.kind,
        m.place.seq
    );
    let open = row::open_items(ctx.hub.as_ref()).await;
    let waits = hgl_ai_kit::wait::list(ctx.hub.as_ref(), "coordinator", 32)
        .await
        .unwrap();
    assert_eq!(
        waits.len(),
        open.len(),
        "wait records do not cover open items"
    );
    for item in &open {
        assert_eq!(
            waits.iter().filter(|w| &w.item == item).count(),
            1,
            "open item {item:?} has not exactly one wait"
        );
    }
}

async fn inputs(ctx: &Ctx) -> Vec<ReviewDecision> {
    service().review_inputs(ctx.hub.as_ref()).await.unwrap()
}

async fn one(ctx: &Ctx) -> ReviewDecision {
    let mut rows = inputs(ctx).await;
    assert_eq!(rows.len(), 1);
    rows.pop().unwrap()
}

async fn labels(p: &Player, ctx: &Ctx, seq: u64, repo: &str, issue: u64, risk: &str) {
    let mut m = event("forge/evt.forge.issue.v1.examples/ok/labelled", seq);
    m.env.about.as_mut().unwrap().repo = Some(repo.into());
    m.body["number"] = json!(issue);
    m.body["names"][2] = json!(format!("risk:{risk}"));
    revise(p, "state", "doc.state.task.ready", |r| {
        r["repo"] = json!(repo);
        r["issue"] = json!(issue);
        r.as_object_mut().unwrap().remove("queue");
    })
    .await;
    fold(p, &m).await;
    play(ctx, &m).await;
}

async fn prepared() -> (Player, UnitToml, Ctx) {
    let (p, unit, ctx, _) = setup().await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["models"]["model-a"] = json!({"family":"one"});
        r["models"]["model-b"] = json!({"family":"two"});
    })
    .await;
    labels(&p, &ctx, 1, "demo", 12, "ordinary").await;
    play(&ctx, &pr(2, "unlabelled", HEAD, None)).await;
    play(&ctx, &writer(3)).await;
    assert!(inputs(&ctx).await.is_empty());
    (p, unit, ctx)
}

/// A decision on the review inputs, not a step that follows from them.
fn on_inputs(m: &Message) -> bool {
    m.env.id.starts_with("inputs-")
}

/// `prepared`, with the other units' answers: a change that needs no review
/// asks the lander at once.
async fn answered() -> (Player, UnitToml, Ctx, Answering) {
    let (p, unit, ctx) = prepared().await;
    let answering = p.answer_requests(&unit).await;
    (p, unit, ctx, answering)
}

#[tokio::test]
async fn verified_open_and_ready_in_either_order_recover_after_each_write() {
    for first_ready in [true, false] {
        for cut in [POOL, "evt.coordinator.decision"] {
            let (mut p, unit, ctx, _a) = answered().await;
            play(&ctx, &pr(4, "read", HEAD, None)).await;
            let (first, second) = if first_ready {
                (
                    ready(5, HEAD, None),
                    pr(6, "opened-with-files", HEAD, Some(12)),
                )
            } else {
                (
                    pr(5, "opened-with-files", HEAD, Some(12)),
                    ready(6, HEAD, Some(40)),
                )
            };
            play(&ctx, &first).await;
            assert!(one(&ctx).await.choice.is_err());
            p.hub.cut(cut, 0);
            assert!(matches!(
                service().handle(&ctx, &second).await,
                Handled::Stuck(_)
            ));
            play(&ctx, &second).await;
            play(&ctx, &first).await;
            play(&ctx, &second).await;
            let step = one(&ctx).await;
            assert_eq!(step.trigger, 6);
            assert_eq!((step.task.issue, step.pr), (12, Some(40)));
            let candidate = step.choice.unwrap();
            assert_eq!(candidate.head, HEAD);
            assert_eq!(candidate.writers, ["one".to_string()].into());
            assert_eq!(candidate.ready_at, if first_ready { 5 } else { 6 });
            assert_eq!(candidate.assessment.tier, 2);
            assert!(!candidate.assessment.review_receipt);
            let all: Vec<_> = p.hub.stored().iter().map(|s| s.decode().unwrap()).collect();
            // No review is due, so one land step follows the inputs.
            assert_eq!(all.iter().filter(|m| m.body["action"] == "land").count(), 1);
            let events: Vec<_> = all.iter().filter(|m| on_inputs(m)).collect();
            assert_eq!(events.len(), 2);
            assert_eq!(events[1].body["supersedes"], events[0].env.id);
            assert_eq!(events[1].body["action"], "candidate");
            assert_eq!(events[1].body["state"], "applied");
            assert_eq!(events[1].body["tier"], 2);
            assert!(events[0].body.get("tier").is_none());
            assert_eq!(p.check_published(&unit), Vec::<String>::new());
        }
    }
}

#[tokio::test]
async fn unbound_webhook_and_same_sha_cannot_stand_for_a_binding() {
    let (_p, _, ctx, _a) = answered().await;
    play(&ctx, &ready(4, HEAD, None)).await;
    play(&ctx, &pr(5, "opened-with-files", HEAD, None)).await;
    let mut other = pr(6, "opened-with-files", HEAD, Some(13));
    other.env.about.as_mut().unwrap().pr = Some(41);
    play(&ctx, &other).await;
    assert!(inputs(&ctx).await.iter().all(|s| s.choice.is_err()));
    play(&ctx, &pr(7, "read", HEAD, Some(12))).await;
    let rows = inputs(&ctx).await;
    assert_eq!(rows[0].task.issue, 12);
    assert_eq!(rows[0].choice.as_ref().unwrap().pr, 40);
    assert!(rows[1].choice.is_err());
    let mut conflict = pr(9, "opened-with-files", HEAD, Some(12));
    conflict.env.about.as_mut().unwrap().pr = Some(42);
    for m in [
        pr(8, "read", HEAD, Some(13)),
        conflict,
        ready(10, HEAD, Some(41)),
    ] {
        assert!(matches!(
            service().handle(&ctx, &m).await,
            Handled::Refused(_)
        ));
    }
    assert_eq!(inputs(&ctx).await, rows);
}

#[tokio::test]
async fn pending_wrong_pr_partial_comparison_draft_and_unknown_family_wait() {
    let (p, _, ctx, _a) = answered().await;
    play(&ctx, &ready(4, HEAD, Some(41))).await;
    let mut partial = pr(5, "opened-with-files", HEAD, Some(12));
    partial.body["whole"] = json!(false);
    play(&ctx, &partial).await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("another PR"));
    play(&ctx, &ready(6, HEAD, Some(40))).await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("comparison"));
    let mut draft = pr(7, "read", HEAD, None);
    draft.body["draft"] = json!(true);
    play(&ctx, &draft).await;
    play(&ctx, &pr(8, "opened-with-files", HEAD, Some(12))).await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("draft"));
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["models"].as_object_mut().unwrap().remove("model-a");
    })
    .await;
    play(&ctx, &pr(9, "read", HEAD, None)).await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("family"));
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["models"]["model-a"] = json!({"family":"one"})
    })
    .await;
    assert!(one(&ctx).await.choice.is_ok());
}

#[tokio::test]
async fn a_push_supersedes_the_step_and_old_evidence_cannot_reopen_it() {
    let (p, _, ctx, _a) = answered().await;
    let first = ready(4, HEAD, None);
    let old = pr(5, "opened-with-files", HEAD, Some(12));
    play(&ctx, &first).await;
    play(&ctx, &old).await;
    play(&ctx, &pr(6, "read", HEAD, None)).await;
    assert!(one(&ctx).await.choice.is_ok());
    let sync = pr(7, "synchronized-with-files", NEXT, None);
    play(&ctx, &sync).await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("Ready"));
    for m in [
        &old,
        &first,
        &ready(8, HEAD, Some(40)),
        &pr(9, "read", HEAD, Some(12)),
    ] {
        play(&ctx, m).await;
        assert_eq!(one(&ctx).await.trigger, 7);
    }
    play(&ctx, &ready(10, NEXT, Some(40))).await;
    // The bound read at 9 is a new contradictory observation. Another
    // push must confirm NEXT before its comparison can qualify.
    assert!(one(&ctx).await.choice.unwrap_err().contains("new push"));
    let mut confirmed = pr(11, "synchronized", NEXT, Some(12));
    confirmed.body["push"] = json!(78);
    play(&ctx, &confirmed).await;
    play(&ctx, &ready(12, NEXT, Some(40))).await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("comparison"));
    let mut moved = pr(13, "opened-with-files", NEXT, Some(12));
    moved.body["files"] = json!(["sensitive/gate.rs", "design/card"]);
    play(&ctx, &moved).await;
    play(&ctx, &pr(14, "read", NEXT, None)).await;
    play(&ctx, &pr(15, "unlabelled", NEXT, None)).await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("writer"));
    let mut second = writer(16);
    second.body["id"] = json!("20261220T090000Z-next");
    second.body["start_head"] = json!(HEAD);
    second.body["end_head"] = json!(NEXT);
    second.body["family"] = json!("two");
    second.body["model"] = json!("model-b");
    second.body["seat"] = json!({"kind":"topic","name":"designer","repo":"demo","issue":12});
    second.body["role"] = json!("designer");
    play(&ctx, &second).await;
    let c = one(&ctx).await.choice.unwrap();
    assert_eq!(c.assessment.tier, 3);
    assert_eq!(c.assessment.bar, Some(Bar::Architect));
    assert!(c.assessment.review_receipt);
    assert_eq!(c.writers, ["one".into(), "two".into()].into());
    let mut close = pr(17, "opened", NEXT, None);
    close.body = json!({"kind":"pull-request-closed","closed_at":"2026-12-20T09:00:00Z"});
    play(&ctx, &close).await;
    let count = p.hub.stored().len();
    for m in [&sync, &moved, &ready(18, NEXT, None), &old, &first] {
        play(&ctx, m).await;
        assert_eq!(one(&ctx).await.choice.unwrap_err(), "PR closed");
    }
    assert_eq!(p.hub.stored().len(), count);
    // The opening starts a new visit, which the Ready at 18 came before.
    for m in [
        &pr(19, "opened-with-files", NEXT, Some(12)),
        &pr(20, "read", NEXT, None),
        &pr(21, "unlabelled", NEXT, None),
        &old,
        &first,
    ] {
        play(&ctx, m).await;
        assert!(one(&ctx).await.choice.unwrap_err().contains("Ready"));
    }
    play(&ctx, &ready(22, NEXT, None)).await;
    assert_eq!(one(&ctx).await.choice.unwrap().ready_at, 22);
}

#[tokio::test]
async fn task_labels_and_pr_labels_raise_the_tier_independently() {
    let (p, _, ctx, _a) = answered().await;
    play(&ctx, &ready(4, HEAD, None)).await;
    play(&ctx, &pr(5, "opened-with-files", HEAD, Some(12))).await;
    play(&ctx, &pr(6, "read", HEAD, None)).await;
    let mut raise = pr(7, "labelled", HEAD, None);
    raise.body["names"] = json!(["TIER-3"]);
    play(&ctx, &raise).await;
    let c = one(&ctx).await.choice.unwrap();
    assert_eq!(c.assessment.tier, 3);
    assert!(c.assessment.review_receipt);
    assert_eq!(c.assessment.bar, None);
    play(&ctx, &pr(8, "unlabelled", HEAD, None)).await;
    play(&ctx, &raise).await;
    assert_eq!(one(&ctx).await.choice.unwrap().assessment.tier, 2);
    labels(&p, &ctx, 9, "demo", 12, "sensitive").await;
    let c = one(&ctx).await.choice.unwrap();
    assert_eq!(c.class.risk, Risk::Sensitive);
    assert_eq!(c.assessment.tier, 3);
    labels(&p, &ctx, 10, "demo", 12, "unknown").await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("risk"));
}

#[tokio::test]
async fn owed_round_end_needs_both_statements_and_the_original_family() {
    for (v, reverse) in [(2, false), (2, true), (3, false), (3, true)] {
        let (_p, _, ctx, _a) = answered().await;
        play(&ctx, &ready(4, NEXT, None)).await;
        play(&ctx, &pr(5, "opened-with-files", NEXT, Some(12))).await;
        play(&ctx, &pr(6, "read", NEXT, None)).await;
        play(&ctx, &pr(7, "unlabelled", NEXT, None)).await;
        let mut owed = event(
            "bridge/evt.bridge.turn.v2.examples/ok/failed-round-end-owed",
            8,
        );
        owed.body["family"] = json!("two");
        owed.body["model"] = json!("model-b");
        owed.body.as_object_mut().unwrap().remove("end_head");
        let mut done = event("bridge/evt.bridge.turn.v2.examples/ok/round-end-done", 9);
        done.body["from_turn"] = json!(owed.env.id);
        done.body["family"] = json!("two");
        (owed.env.v, done.env.v) = (v, v);
        let (a, b) = if reverse {
            (&done, &owed)
        } else {
            (&owed, &done)
        };
        play(&ctx, a).await;
        assert!(one(&ctx).await.choice.unwrap_err().contains("ow"));
        play(&ctx, b).await;
        play(&ctx, a).await;
        let c = one(&ctx).await.choice.unwrap();
        assert_eq!(c.writers, ["one".into(), "two".into()].into());
        done.place.seq = 10;
        done.env.id.push('x');
        done.body["binding"] = json!(2);
        play(&ctx, &done).await;
        assert!(one(&ctx).await.choice.unwrap_err().contains("conflicting"));
    }
}

#[tokio::test]
async fn gap_and_foreign_turn_cannot_supply_a_chain() {
    let (_p, _, ctx, _a) = answered().await;
    play(&ctx, &ready(4, NEXT, None)).await;
    play(&ctx, &pr(5, "opened-with-files", NEXT, Some(12))).await;
    play(&ctx, &pr(6, "read", NEXT, None)).await;
    play(&ctx, &pr(7, "unlabelled", NEXT, None)).await;
    let mut second = writer(8);
    second.body["id"] = json!("20261220T090000Z-next");
    second.body["start_head"] = json!("a".repeat(40));
    second.body["end_head"] = json!(NEXT);
    let mut foreign = second.clone();
    foreign.body["seat"]["issue"] = json!(13);
    assert!(matches!(
        service().handle(&ctx, &foreign).await,
        Handled::Refused(_)
    ));
    play(&ctx, &second).await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("gap"));
    let mut middle = writer(9);
    middle.body["id"] = json!("20261219T100000Z-middle");
    middle.body["start_head"] = json!(HEAD);
    middle.body["end_head"] = second.body["start_head"].clone();
    play(&ctx, &middle).await;
    assert!(one(&ctx).await.choice.is_ok());
}

#[tokio::test]
async fn priority_then_ready_order_survives_task_switches_and_same_head() {
    let (p, _, ctx, _a) = answered().await;
    play(&ctx, &ready(4, HEAD, None)).await;
    for (base, repo, issue, number) in [(5, "demo", 11, 41), (11, "other", 12, 40)] {
        labels(&p, &ctx, base, repo, issue, "ordinary").await;
        let mut end = writer(base + 1);
        for key in ["seat", "task"] {
            end.body[key]["repo"] = json!(repo);
            end.body[key]["issue"] = json!(issue);
        }
        let mut r = ready(base + 2, HEAD, None);
        r.body = json!({"text":"Ready"});
        for mut m in [
            end,
            r,
            pr(base + 3, "unlabelled", HEAD, None),
            pr(base + 4, "read", HEAD, None),
            pr(base + 5, "opened-with-files", HEAD, Some(issue)),
        ] {
            let a = m.env.about.as_mut().unwrap();
            a.repo = Some(repo.into());
            if a.issue.is_some() {
                a.issue = Some(issue);
            }
            if a.pr.is_some() {
                a.pr = Some(number);
            }
            play(&ctx, &m).await;
        }
    }
    play(&ctx, &pr(17, "read", HEAD, None)).await;
    play(&ctx, &pr(18, "opened-with-files", HEAD, Some(12))).await;
    let order = |rows: Vec<ReviewDecision>| {
        rows.into_iter()
            .map(|s| s.choice.unwrap().ready_at)
            .collect::<Vec<_>>()
    };
    assert_eq!(order(inputs(&ctx).await), [4, 7, 13]);
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["queue_priority"] = json!(["other"])
    })
    .await;
    assert_eq!(order(inputs(&ctx).await), [13, 4, 7]);
    play(&ctx, &ready(19, HEAD, Some(40))).await;
    assert_eq!(order(inputs(&ctx).await), [13, 7, 19]);
}

#[tokio::test]
async fn ready_and_pr_do_not_spend_or_release_a_reservation_at_full_capacity() {
    let (p, unit, ctx, m) = setup().await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(1)
    })
    .await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    let pool = async || row::pool(&ctx).await.value;
    let before = pool().await;
    assert_eq!(before["reservations"].as_array().unwrap().len(), 1);
    let mut r = ready(2, HEAD, None);
    r.body = json!({"text":"Ready"});
    let issue = m.body["number"].as_u64().unwrap();
    for mut event in [r, pr(3, "opened-with-files", HEAD, Some(issue))] {
        let a = event.env.about.as_mut().unwrap();
        a.repo = m.env.about.as_ref().unwrap().repo.clone();
        a.issue = Some(issue);
        play(&ctx, &event).await;
    }
    let after = pool().await;
    for field in ["reservations", "reserved_asks"] {
        assert_eq!(before[field], after[field]);
    }
    let mut next = next_task(&p, &m).await;
    next.place.seq = 4;
    fold(&p, &next).await;
    play(&ctx, &next).await;
    assert!(
        p.hub.stored().last().unwrap().decode().unwrap().body["reason"]
            .as_str()
            .unwrap()
            .contains("tasks in hand")
    );
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn skipped_comparison_can_complete_a_bound_read_and_replays_keep_the_original_step() {
    let (p, _, ctx, _a) = answered().await;
    let first = ready(4, HEAD, None);
    let files = pr(5, "opened-with-files", HEAD, None);
    let read = pr(6, "read", HEAD, Some(12));
    play(&ctx, &first).await;
    play(&ctx, &read).await;
    assert!(one(&ctx).await.choice.unwrap_err().contains("comparison"));
    play(&ctx, &files).await;
    assert_eq!(one(&ctx).await.trigger, 5);
    assert!(one(&ctx).await.choice.is_ok());
    let count = p.hub.stored().len();
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["models"]["model-a"]["family"] = json!("two")
    })
    .await;
    for event in [files, read, first, writer(3)] {
        play(&ctx, &event).await;
        assert!(one(&ctx).await.choice.unwrap_err().contains("family"));
    }
    assert_eq!(p.hub.stored().len(), count);
}

#[tokio::test]
async fn missing_writer_end_and_carried_history_survive_restart_and_task_closure() {
    let (p, _, ctx, _a) = answered().await;
    let mut began = event("bridge/evt.bridge.turn.v2.examples/ok/started", 5);
    began.body["id"] = json!("20261219T100000Z-carried");
    began.body["start_head"] = json!(HEAD);
    began.body["model"] = json!("model-b");
    began.body["family"] = json!("two");
    // Deliver the earlier worker start last.
    let mut carried = event("bridge/evt.bridge.turn.v2.examples/ok/started", 4);
    carried.body["model"] = json!("model-a");
    carried.body["family"] = json!("one");
    carried.body["carried"] = carried.body["start_head"].clone();
    carried.body["wrote"] = json!(["earlier"]);
    play(&ctx, &began).await;
    play(&ctx, &carried).await;
    let r = ready(6, HEAD, None);
    let bound = pr(7, "opened-with-files", HEAD, Some(12));
    play(&ctx, &r).await;
    play(&ctx, &bound).await;
    play(&ctx, &pr(8, "read", HEAD, None)).await;
    assert!(
        one(&ctx)
            .await
            .choice
            .unwrap_err()
            .contains("missing writer end")
    );
    let mut end = writer(9);
    end.body["id"] = began.body["id"].clone();
    end.body["model"] = json!("model-b");
    end.body["family"] = json!("two");
    end.body["start_head"] = json!(HEAD);
    play(&ctx, &end).await;
    assert_eq!(
        one(&ctx).await.choice.unwrap().writers,
        ["earlier".into(), "one".into(), "two".into()].into()
    );
    let mut close = event("forge/evt.forge.issue.v1.examples/ok/labelled", 10);
    close.env.about.as_mut().unwrap().repo = Some("demo".into());
    close.body = json!({"kind":"issue-closed","number":12,"closed_at":"2026-12-20T09:00:00Z"});
    play(&ctx, &close).await;
    // The PR can still have merged, so its own end comes first.
    assert!(one(&ctx).await.choice.unwrap_err().contains("issue closed"));
    let mut shut = pr(11, "merged", HEAD, None);
    shut.body = json!({"kind":"pull-request-closed","closed_at":"2026-12-20T09:00:00Z"});
    play(&ctx, &shut).await;
    let count = p.hub.stored().len();
    for event in [&r, &bound, &end, &close, &shut] {
        play(&ctx, event).await;
    }
    assert!(inputs(&ctx).await.is_empty());
    assert_eq!(p.hub.stored().len(), count);
}

#[tokio::test]
async fn only_authenticated_complete_envelopes_supply_a_ready_or_a_binding() {
    let (_p, _, ctx, _a) = answered().await;
    let mut bad = ready(4, HEAD, None);
    bad.env.sender = "forge".into();
    let mut short = ready(5, HEAD, None);
    short.env.about.as_mut().unwrap().head = Some(HEAD[..12].into());
    let mut empty = ready(6, HEAD, None);
    empty.env.about.as_mut().unwrap().head = None;
    let mut fake = pr(7, "opened-with-files", HEAD, Some(12));
    fake.env.sender = "bridge.other".into();
    for event in [bad, short, empty, fake] {
        assert!(matches!(
            service().handle(&ctx, &event).await,
            Handled::Refused(_)
        ));
    }
    assert!(inputs(&ctx).await.is_empty());
    play(&ctx, &ready(8, HEAD, Some(40))).await;
    let mut push = pr(9, "synchronized-with-files", HEAD, Some(12));
    push.body["whole"] = json!(true);
    play(&ctx, &push).await;
    assert_eq!(one(&ctx).await.pr, None);
}

#[path = "review/regressions.rs"]
mod regressions;

#[path = "review/ready_branch.rs"]
mod ready_branch;

#[path = "review/ready_seat.rs"]
mod ready_seat;

#[path = "review/reconciliation.rs"]
mod reconciliation;

#[path = "review/reopened.rs"]
mod reopened;

#[path = "review/deputy.rs"]
mod deputy;

#[path = "review/visits.rs"]
mod visits;

#[path = "review/routing.rs"]
pub(crate) mod routing;
