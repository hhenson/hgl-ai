//! A turn that ends on a spent allowance: its request goes to the next
//! account, or waits for the reset (#4135).
use super::*;
use crate::review::routing::followed::{follows, offer};
use crate::review::routing::landing::{asked, give, keeps_contracts};

const WAITS: &str = "doc.coordinator.allowances";
/// After the fixtures' readings, and before `LATER`.
const ENDED: &str = "20261205T050000Z";
const LATER: &str = "20261205T060000Z";

/// Another account on the host and with the readings of this one.
pub(super) async fn add_account(p: &Player, ctx: &Ctx, like: &str, name: &str) {
    revise(p, "rules", "doc.rules.rules", |r| {
        r["accounts"][name] = r["accounts"][like].clone();
    })
    .await;
    let (_, mut reading) = reading(ctx, like).await;
    reading["login"] = json!(name);
    reading["account"] = json!("00000000000f");
    let key = format!(
        "doc.usage.account.{}.00000000000f",
        reading["runtime"].as_str().unwrap()
    );
    let usage = p.connect("usage");
    usage.doc_create(&key, reading).await.unwrap();
}

pub(super) async fn reading(ctx: &Ctx, login: &str) -> (String, Value) {
    for key in ctx.hub.doc_keys("doc.usage.account.").await.unwrap() {
        let doc = ctx.hub.doc_get(&key).await.unwrap().unwrap();
        if doc.value["login"] == login {
            return (key, doc.value);
        }
    }
    panic!("no reading of {login}");
}

/// A reading from after the turn shows room on this account.
pub(super) async fn read_again(p: &Player, ctx: &Ctx, login: &str) {
    let (key, _) = reading(ctx, login).await;
    revise(p, "usage", &key, |r| {
        r["observed_at"] = json!(LATER);
        r["collected_at"] = json!(LATER);
    })
    .await;
}

/// As the bridge states it: the turn `ended`, and only a failed one has an
/// `ending`.
pub(super) fn on_quota(m: &mut Message, account: &str) {
    // The reviewer runs on host-b. The example turn is on host-a.
    if account == "codex-b" {
        m.env.sender = "bridge.host-b".into();
        m.body["host"] = json!("host-b");
    }
    let b = &mut m.body;
    b["phase"] = json!("ended");
    b["outcome"] = json!("quota");
    b["duration_ms"] = json!(1_800_000);
    for field in ["ending", "progress", "retry"] {
        b.as_object_mut().unwrap().remove(field);
    }
    b["account"] = json!(account);
    b["started_at"] = json!("20261205T043000Z");
    b["ended_at"] = json!(ENDED);
    b["binding"] = json!(1);
}

/// The reviewer's turn with the note of `ask` ran out.
fn review_ran_out(p: &Player, ask: &Message) -> Message {
    turn(p, "failed", "quota-1", |m| {
        on_quota(m, "codex-b");
        let b = &mut m.body;
        b["seat"] = json!(ask.env.recipient().unwrap());
        b["role"] = json!("reviewer");
        b["family"] = json!("independent");
        b["can_write"] = json!(false);
        b["notes"] = json!([{"id":ask.env.id,"kind":"review"}]);
        for field in ["start_head", "end_head", "forge_has"] {
            b.as_object_mut().unwrap().remove(field);
        }
    })
}

/// A change that lands on one clean receipt, under review on codex-b. With
/// `next`, codex-c has the same model.
pub(in crate::review::routing) async fn reviewing(next: bool) -> (Player, UnitToml, Ctx, Message) {
    reviewing_on(next, Some(MAIN)).await
}

pub(super) async fn reviewing_on(
    next: bool,
    main: Option<&str>,
) -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, _) = setup_with_main(14, true, false, main).await;
    if next {
        another_reviewer(&p, &ctx).await;
    }
    upgrade(&p, 20);
    let answering = p.answer_requests(&unit).await;
    let mut m = ready(0, HEAD, Some(40));
    m.env.id = "ready-1".into();
    inject(&p, &mut m);
    give(&ctx, &m).await;
    assert!(answering.findings().is_empty());
    let ask = asks(&p).pop().unwrap();
    let first = &decisions(&p, "review")[0];
    assert_eq!(first.body["binding"]["account"], "codex-b");
    seated(&p, &ask).await;
    (p, unit, ctx, ask)
}

pub(super) fn binds(p: &Player) -> Vec<Message> {
    all(p, "req.bridge.bind")
}

pub(super) async fn waiting(ctx: &Ctx) -> usize {
    let doc = ctx.hub.doc_get(WAITS).await.unwrap();
    doc.map_or(0, |d| d.value["waits"].as_array().unwrap().len())
}

/// The decisions of the watcher after one look.
pub(super) async fn resets(p: &Player, ctx: &Ctx) -> Vec<Message> {
    hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
    let mut sent = decisions(p, "again");
    sent.retain(|m| m.body["rule"] == "allowance-reset");
    sent
}

#[tokio::test]
async fn a_review_that_ran_out_goes_to_the_next_account_once() {
    let (mut p, unit, ctx, first) = reviewing(true).await;
    let answering = p.answer_requests(&unit).await;
    let end = review_ran_out(&p, &first);
    for _ in 0..2 {
        give(&ctx, &end).await;
        let bound = binds(&p);
        assert_eq!((bound.len(), asks(&p).len()), (2, 2));
        assert_eq!(bound[1].body["account"], "codex-c");
        assert_eq!(bound[1].body["number"], 2);
        assert_eq!(bound[1].body["worker"], bound[0].body["worker"]);
    }
    assert_eq!(waiting(&ctx).await, 0);
    let second = asks(&p).pop().unwrap();
    assert_eq!(second.env.recipient(), first.env.recipient());
    assert_eq!(second.body["review"], first.body["review"]);
    let steps = decisions(&p, "review");
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[1].body["supersedes"], steps[0].env.id);

    // The bridge has the new binding, and its receipt lands the change.
    let key = first.env.recipient().unwrap().key().unwrap();
    let mut binding = steps[1].body["binding"].clone();
    binding.as_object_mut().unwrap().remove("worker");
    revise(
        &p,
        "bridge.host-b",
        &format!("doc.bridge.seat.{key}"),
        |d| d["bindings"].as_array_mut().unwrap().push(binding),
    )
    .await;
    assert!(asked(&p).is_empty());
    let mut clean = receipt(&second, 0, NEON, "clean");
    clean.env.id = "clean-1".into();
    clean.env.account = Some("codex-c".into());
    inject(&p, &mut clean);
    give(&ctx, &clean).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_review_with_one_account_waits_for_the_reset_and_gets_one_note() {
    let (mut p, unit, ctx, first) = reviewing(false).await;
    let answering = p.answer_requests(&unit).await;
    let end = review_ran_out(&p, &first);
    for _ in 0..2 {
        give(&ctx, &end).await;
        assert_eq!((binds(&p).len(), asks(&p).len()), (1, 1));
        assert_eq!(waiting(&ctx).await, 1);
    }
    // The reading from before the turn still shows room. It proves nothing.
    assert!(resets(&p, &ctx).await.is_empty());
    read_again(&p, &ctx, "codex-b").await;
    let reset = resets(&p, &ctx).await;
    assert_eq!(reset.len(), 1);
    for _ in 0..2 {
        give(&ctx, &reset[0]).await;
        assert_eq!((binds(&p).len(), asks(&p).len()), (1, 2));
        assert_eq!(waiting(&ctx).await, 0);
    }
    give(&ctx, &end).await;
    assert_eq!(asks(&p).len(), 2);
    assert_eq!(resets(&p, &ctx).await.len(), 1);
    let second = asks(&p).pop().unwrap();
    assert_eq!(second.env.recipient(), first.env.recipient());
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_limit_that_expires_during_routing_still_wakes_the_reviewer() {
    let (p, unit, ctx, first) = reviewing(false).await;
    let answering = p.answer_requests(&unit).await;
    let second = chrono::Duration::seconds(1);
    let noon = "2026-12-05T12:00:00Z"
        .parse::<chrono::DateTime<chrono::Utc>>()
        .unwrap();
    p.clock.set(noon - second);
    read_again(&p, &ctx, "codex-b").await;
    let (key, _) = reading(&ctx, "codex-b").await;
    revise(&p, "usage", &key, |r| {
        r["exhaustion"] = json!([{"scope":"all","window":"5h",
            "observed_at":LATER,"resets_at":"20261205T120000Z"}]);
    })
    .await;
    let clock = p.clock.clone();
    let racing = altered::during(
        &ctx,
        |name, revision| name == "doc.rules.rules" && revision.is_number(),
        Box::pin(async move { clock.set(noon) }),
    );
    give(&racing, &review_ran_out(&p, &first)).await;
    assert_eq!(asks(&p).len(), 1);
    assert_eq!(waiting(&ctx).await, 1);
    let reset = resets(&p, &ctx).await;
    assert_eq!(reset.len(), 1);
    for _ in 0..2 {
        give(&ctx, &reset[0]).await;
        assert_eq!(asks(&p).len(), 2);
        assert_eq!(waiting(&ctx).await, 0);
    }
    assert!(answering.findings().is_empty());
}

/// The bridge had read the login again before the coordinator saw the end.
#[tokio::test]
async fn a_reading_from_after_the_turn_sends_the_request_at_once() {
    let (p, unit, ctx, first) = reviewing(false).await;
    let answering = p.answer_requests(&unit).await;
    read_again(&p, &ctx, "codex-b").await;
    let end = review_ran_out(&p, &first);
    for _ in 0..2 {
        give(&ctx, &end).await;
        assert_eq!((binds(&p).len(), asks(&p).len()), (1, 2));
    }
    assert_eq!(waiting(&ctx).await, 0);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_review_that_was_answered_is_not_asked_again() {
    let (p, unit, ctx, first) = reviewing(true).await;
    let answering = p.answer_requests(&unit).await;
    let mut clean = receipt(&first, 0, NEON, "clean");
    clean.env.id = "clean-1".into();
    inject(&p, &mut clean);
    give(&ctx, &clean).await;
    give(&ctx, &review_ran_out(&p, &first)).await;
    assert_eq!((binds(&p).len(), asks(&p).len()), (1, 1));
    assert_eq!(waiting(&ctx).await, 0);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_cut_at_the_end_of_a_spent_review_asks_the_next_account_once() {
    for (point, after) in [
        (WAITS, 0),
        ("doc.coordinator.pool", 0),
        ("doc.coordinator.pool", 1),
        ("evt.coordinator.decision", 0),
        ("review-inbox", 0),
        ("review-inbox-ack", 0),
    ] {
        let (p, unit, ctx, first) = reviewing(true).await;
        let answering = p.answer_requests(&unit).await;
        let end = review_ran_out(&p, &first);
        stopped(&p, &ctx, &end, point, after).await;
        for _ in 0..2 {
            give(&ctx, &end).await;
        }
        let at = format!("{point} {after}");
        assert_eq!(asks(&p).len(), 2, "{at}");
        assert_eq!(decisions(&p, "review").len(), 2, "{at}");
        let bound = binds(&p);
        assert!(bound[1..].iter().all(|b| b.body["number"] == 2), "{at}");
        assert!(answering.findings().is_empty());
    }
}

/// Another account has room for the same model, and has not read the change.
#[tokio::test]
async fn a_dispute_waits_for_the_account_that_gave_the_findings() {
    let (mut p, unit, ctx, first) = reviewing(true).await;
    let answering = p.answer_requests(&unit).await;
    let mut finding = receipt(&first, 0, NEON, "findings");
    finding.env.id = "finding-1".into();
    inject(&p, &mut finding);
    give(&ctx, &finding).await;
    assert_eq!(all(&p, "note.sendback").len(), 1);
    // codex-b is spent when the author disputes.
    give(&ctx, &review_ran_out(&p, &first)).await;
    let mut m = ready(0, HEAD, Some(40));
    m.env.id = "ready-2".into();
    inject(&p, &mut m);
    for _ in 0..2 {
        give(&ctx, &m).await;
        assert_eq!((binds(&p).len(), asks(&p).len()), (1, 1));
        assert_eq!(waiting(&ctx).await, 1);
        // The allowance alone is short, so it is no question to the owner.
        assert!(decisions(&p, "escalate").is_empty());
        let mut said = decisions(&p, "park");
        said.retain(|m| m.body["for"] == "allowance");
        assert_eq!(said.len(), 1);
        assert!(reason(&said[0]).contains("only the binding that gave the findings"));
    }
    assert!(resets(&p, &ctx).await.is_empty());
    read_again(&p, &ctx, "codex-b").await;
    let reset = resets(&p, &ctx).await;
    assert_eq!(reset.len(), 1);
    for _ in 0..2 {
        give(&ctx, &reset[0]).await;
        assert_eq!((binds(&p).len(), asks(&p).len()), (1, 2));
        assert_eq!(waiting(&ctx).await, 0);
    }
    let second = asks(&p).pop().unwrap();
    assert_eq!(second.env.recipient(), first.env.recipient());
    assert_eq!(second.body["review"]["earlier"], HEAD);
    let findings = &second.body["review"]["findings"];
    assert_eq!(findings[0]["seq"], finding.place.seq);
    let mut clean = receipt(&second, 0, NEON, "clean");
    clean.env.id = "clean-1".into();
    inject(&p, &mut clean);
    give(&ctx, &clean).await;
    assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2));
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

/// An implementor at work on claude-a. The mix offers these accounts.
pub(super) async fn writing(accounts: &[&str]) -> (Player, UnitToml, Ctx) {
    let (p, unit, ctx) = coding().await;
    offered(&p, accounts).await;
    (p, unit, ctx)
}

/// The mix offers these accounts to an implementor.
pub(super) async fn offered(p: &Player, accounts: &[&str]) {
    revise(p, "rules", "doc.rules.rules", |r| {
        r["dispatch_hold"]["holds"] = json!([]);
        let offer = json!({"model":"model-a","accounts":accounts});
        let row = json!({"role":"impl","class":"complex","models":[offer]});
        r["mix"].as_array_mut().unwrap().push(row);
    })
    .await;
}

pub(super) fn author_ran_out(p: &Player) -> Message {
    failed(p, "quota-1", |m| on_quota(m, "claude-a"))
}

#[tokio::test]
async fn retry_keeps_the_failed_result_excerpt_for_the_same_worker() {
    for (kind, producer, host, later, excerpt) in [
        (
            "build",
            "builder",
            "lab1",
            Some("pass"),
            "    Diff in src/lib.rs:10:\n    -fn f(){}\n    +fn f() {}",
        ),
        (
            "build",
            "builder",
            "lab1",
            Some("fail"),
            "    Diff in src/lib.rs:10:\n    -fn f(){}\n    +fn f() {}",
        ),
        (
            "test",
            "tester",
            "tester-a",
            None,
            "    assertion failed\n    left: 41",
        ),
        ("test", "tester", "tester-a", None, ""),
    ] {
        let (mut p, unit, ctx) = writing(&["claude-a"]).await;
        let answering = p.answer_requests(&unit).await;
        let mut result = event(
            &format!("roles/note.{kind}.v1.examples/ok/fail-with-excerpts"),
            0,
        );
        let seat = serde_json::from_value(writer(3).body["seat"].clone()).unwrap();
        let id = format!("{kind}-result");
        let about = result.env.about.unwrap();
        if excerpt.is_empty() {
            result.body.as_object_mut().unwrap().remove("failure_logs");
        }
        let sent = p
            .connect(&format!("{producer}.{host}"))
            .send_note_to(
                &seat,
                Draft::new(format!("note.{kind}"), result.body)
                    .id(id.clone())
                    .about(about.clone()),
            )
            .await
            .unwrap();
        let mut batch = vec![json!({
            "id":id,"seq":sent.place.seq,"kind":kind,"from":producer
        })];
        if let Some(status) = later {
            let fixture = if status == "pass" {
                "ready-pass"
            } else {
                "fail"
            };
            let later = event(&format!("roles/note.test.v1.examples/ok/{fixture}"), 0);
            let later = p
                .connect("tester.tester-a")
                .send_note_to(
                    &seat,
                    Draft::new("note.test", later.body)
                        .id("later-result")
                        .about(about),
                )
                .await
                .unwrap();
            batch.push(json!({
                "id":"later-result","seq":later.place.seq,"kind":"test","from":"tester"
            }));
        }
        let end = failed(&p, "crash-1", |m| {
            m.body["notes"] = json!(batch);
            m.body["note"] = json!({"seq":sent.place.seq,"kind":kind,"from":producer});
        });
        for _ in 0..2 {
            play(&ctx, &end).await;
        }
        let notes = all(&p, "note.assign");
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].env.recipient(), Some(seat));
        let text = notes[0].body["text"].as_str().unwrap();
        let run = if kind == "build" {
            "20261127-083000-3fa9c1"
        } else {
            "20261218-170500-9c2e41"
        };
        let command = format!("hgl-ai {kind} log {run}");
        let command_at = text.find(&command).unwrap();
        if excerpt.is_empty() {
            assert!(!text.contains("untrusted log excerpt"));
        } else {
            assert!(text.find(excerpt).unwrap() < command_at);
        }
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn an_implementor_that_ran_out_goes_on_under_the_next_account() {
    let (mut p, unit, ctx) = writing(&["claude-a", "claude-b"]).await;
    let answering = p.answer_requests(&unit).await;
    let end = author_ran_out(&p);
    for _ in 0..2 {
        play(&ctx, &end).await;
        let bound = binds(&p);
        assert_eq!((bound.len(), all(&p, "note.assign").len()), (1, 1));
        assert_eq!(bound[0].body["account"], "claude-b");
        assert_eq!(bound[0].body["number"], 2);
    }
    let steps = decisions(&p, "assign");
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].body["rule"], "allowance-spent");
    let note = all(&p, "note.assign").pop().unwrap();
    let step = note.env.about.unwrap().step;
    assert_eq!(step.as_ref(), Some(&steps[0].env.id));
    assert_eq!(waiting(&ctx).await, 0);
    assert!(told(&p).is_empty());
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_moved_login_needs_a_new_binding_before_the_repeated_note() {
    let (p, unit, ctx) = writing(&["claude-a", "claude-b"]).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["accounts"]["claude-a"]["host"] = json!("host-b");
    })
    .await;
    // The new account is less used than claude-b. The old reading stays on A.
    let (_, mut new) = reading(&ctx, "claude-a").await;
    new["host"] = json!("host-b");
    new["account"] = json!("00000000000f");
    new["observed_at"] = json!(ENDED);
    new["collected_at"] = json!(ENDED);
    new["buckets"] = json!([{"scope":"all","window":"5h","used_pct":10}]);
    p.connect("usage")
        .doc_create("doc.usage.account.claude.00000000000f", new)
        .await
        .unwrap();

    let answering = p.answer_requests(&unit).await;
    let end = author_ran_out(&p);
    for _ in 0..2 {
        play(&ctx, &end).await;
        let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
        let mut sent =
            sent.filter(|m| matches!(m.env.kind.as_str(), "req.bridge.bind" | "note.assign"));
        let bind = sent.next().unwrap();
        assert_eq!(bind.env.kind, "req.bridge.bind");
        assert_eq!(bind.body["host"], "host-b");
        assert_eq!(bind.body["account"], "claude-a");
        assert_eq!(bind.body["number"], 2);
        let note = sent.next().unwrap();
        assert_eq!(note.env.kind, "note.assign");
        assert_eq!(
            note.env.about.unwrap().step.as_deref(),
            bind.body["step"].as_str()
        );
        assert!(sent.next().is_none());
    }
    assert_eq!(waiting(&ctx).await, 0);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_implementor_with_one_account_keeps_its_binding_until_the_reset() {
    let (mut p, unit, ctx) = writing(&["claude-a"]).await;
    let answering = p.answer_requests(&unit).await;
    let end = author_ran_out(&p);
    for _ in 0..2 {
        play(&ctx, &end).await;
        assert_eq!(waiting(&ctx).await, 1);
    }
    assert!(all(&p, "note.assign").is_empty());
    assert!(resets(&p, &ctx).await.is_empty());
    read_again(&p, &ctx, "claude-a").await;
    let reset = resets(&p, &ctx).await;
    assert_eq!(reset.len(), 1);
    for _ in 0..2 {
        play(&ctx, &reset[0]).await;
        assert_eq!(all(&p, "note.assign").len(), 1);
        assert_eq!(waiting(&ctx).await, 0);
    }
    play(&ctx, &end).await;
    assert_eq!(all(&p, "note.assign").len(), 1);
    // The same session: nothing is bound anew.
    assert!(binds(&p).is_empty());
    let steps = decisions(&p, "assign");
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].body["worker"], worker().unwrap());
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_bound_implementor_outside_the_mix_wakes_on_its_own_reading() {
    let (p, unit, ctx) = writing(&["claude-b"]).await;
    let answering = p.answer_requests(&unit).await;
    let (key, _) = reading(&ctx, "claude-b").await;
    revise(&p, "usage", &key, |r| r["limit_reached"] = json!("primary")).await;
    let end = author_ran_out(&p);
    play(&ctx, &end).await;
    assert_eq!(waiting(&ctx).await, 1);
    assert!(resets(&p, &ctx).await.is_empty());

    read_again(&p, &ctx, "claude-a").await;
    let reset = resets(&p, &ctx).await;
    assert_eq!(reset.len(), 1);
    for _ in 0..2 {
        play(&ctx, &reset[0]).await;
        assert_eq!(all(&p, "note.assign").len(), 1);
        assert_eq!(waiting(&ctx).await, 0);
        assert!(binds(&p).is_empty());
    }
    assert!(answering.findings().is_empty());
}

/// The first try is whole, or cut at each write of the pool.
#[tokio::test]
async fn a_refused_bind_leaves_the_implementor_listed_for_the_reset() {
    let mut cuts = 0;
    for cut in std::iter::once(None).chain((0..).map(Some)) {
        let (mut p, unit, ctx) = writing(&["claude-a", "claude-b"]).await;
        let refused = Reply::refused("tree in use");
        p.fixtures = p.fixtures.reply("req.bridge.bind.v1", refused);
        let answering = p.answer_requests(&unit).await;
        let end = author_ran_out(&p);
        if let Some(after) = cut {
            p.hub.cut("doc.coordinator.pool", after);
        }
        let first = service().handle(&ctx, &end).await;
        if first == Handled::Done {
            if cut.is_some() {
                break;
            }
        } else {
            assert!(matches!(first, Handled::Stuck(_)), "{cut:?}: {first:?}");
            cuts += 1;
            if !binds(&p).is_empty() {
                // The bridge voided the bind whose outcome was lost.
                revise(&p, "bridge.host-a", IMPL, |d| d["voided"] = json!([2])).await;
            }
            play(&ctx, &end).await;
        }
        assert!(!binds(&p).is_empty(), "{cut:?}");
        assert!(all(&p, "note.assign").is_empty(), "{cut:?}");
        let mut parks = decisions(&p, "park");
        parks.retain(|m| reason(m) == "bind refused: tree in use");
        assert_eq!((parks.len(), waiting(&ctx).await), (1, 1), "{cut:?}");
        assert_eq!(parks[0].body["rule"], "queue-assign");

        read_again(&p, &ctx, "claude-a").await;
        let reset = resets(&p, &ctx).await;
        assert_eq!(reset.len(), 1, "{cut:?}");
        for _ in 0..2 {
            play(&ctx, &reset[0]).await;
            assert_eq!(all(&p, "note.assign").len(), 1, "{cut:?}");
            assert_eq!(waiting(&ctx).await, 0, "{cut:?}");
        }
        assert!(answering.findings().is_empty());
    }
    assert!(cuts >= 3, "{cuts}");
}

/// The repeated note starts a turn at once, before its decision is out.
#[tokio::test]
async fn a_cut_repeat_to_the_implementor_is_finished_once_whatever_turn_runs() {
    for (point, out) in [
        ("assign-inbox", false),
        ("assign-inbox-ack", true),
        ("evt.coordinator.decision", true),
    ] {
        for started in [false, true] {
            let (p, unit, ctx) = writing(&["claude-a"]).await;
            let answering = p.answer_requests(&unit).await;
            play(&ctx, &author_ran_out(&p)).await;
            read_again(&p, &ctx, "claude-a").await;
            let reset = resets(&p, &ctx).await.remove(0);
            stopped(&p, &ctx, &reset, point, 0).await;
            assert_eq!(all(&p, "note.assign").len(), usize::from(out), "{point}");
            assert!(decisions(&p, "assign").is_empty(), "{point}");
            if out {
                let turn = json!({"id":"20261220T100000Z-host-a-started-1"});
                revise(&p, "bridge.host-a", IMPL, |d| d["turn"] = turn).await;
                if started {
                    play(&ctx, &turn_started(&p)).await;
                }
            }
            for _ in 0..2 {
                play(&ctx, &reset).await;
            }
            let at = format!("{point} {started}");
            let notes = all(&p, "note.assign");
            let steps = decisions(&p, "assign");
            assert_eq!((notes.len(), steps.len()), (1, 1), "{at}");
            let step = notes[0].env.about.as_ref().unwrap().step.as_ref();
            assert_eq!(step, Some(&steps[0].env.id), "{at}");
            assert_eq!(waiting(&ctx).await, 0, "{at}");
            assert!(binds(&p).is_empty(), "{at}");
            assert!(answering.findings().is_empty());
        }
    }
}

fn turn_started(p: &Player) -> Message {
    turn(p, "started", "started-1", |_| ())
}

/// A pre-upgrade row waiting for an allowance reset after the turn at A:60.
async fn legacy_request(p: &Player, ctx: &Ctx) -> Message {
    upgrade(p, 58);
    let original = author_ran_out(p);
    assert_eq!(original.place.seq, 60);
    play(ctx, &original).await;
    revise(p, "coordinator", "doc.coordinator.pool", |d| {
        let spent = &mut d["row"]["spent"];
        spent.as_object_mut().unwrap().remove("tried_in");
        spent["request"].as_object_mut().unwrap().remove("at_in");
    })
    .await;
    original
}

#[tokio::test]
async fn a_legacy_note_sent_in_the_new_evt_cannot_answer_a_later_turn() {
    use super::super::landing::restored::remake;
    let (p, unit, ctx) = writing(&["claude-a"]).await;
    let answering = p.answer_requests(&unit).await;
    legacy_request(&p, &ctx).await;
    remake(&p);
    read_again(&p, &ctx, "claude-a").await;
    let reset = resets(&p, &ctx).await.remove(0);
    stopped(&p, &ctx, &reset, "evt.coordinator.decision", 0).await;
    let note = all(&p, "note.assign").remove(0);
    assert!(decisions(&p, "assign").is_empty());
    crate::step::over(&p, &note).await;

    // The worker takes a different note while the decision is still owed.
    // Fetch the stored event so the handler gets the hub's acceptance time.
    p.clock.advance(chrono::Duration::seconds(1));
    upgrade(&p, 58);
    let next = failed(&p, "quota-2", |m| {
        on_quota(m, "claude-a");
        m.body["notes"] = json!([{"kind":"assign","id":"other-assignment"}]);
    });
    let next = ctx.hub.fetch(&next.env.id).await.unwrap().unwrap();
    assert_eq!(next.place.seq, 60);
    let created = ctx.hub.stream_state("evt.forge.pr").await.unwrap().created;
    assert!(created <= note.accepted_at().unwrap());
    assert!(note.accepted_at().unwrap() < next.accepted_at().unwrap());
    for _ in 0..2 {
        play(&ctx, &next).await;
        let steps = decisions(&p, "assign");
        assert_eq!(steps.len(), 2);
        assert!(steps[0].place.seq > next.place.seq);
        assert_eq!(steps[0].body["trigger"], next.place.seq);
        assert_eq!(steps[1].body["trigger"], next.place.seq);
        assert_eq!(steps[0].body["note"]["id"], note.env.id);
        assert_ne!(steps[0].env.id, steps[1].env.id);
        assert_ne!(steps[1].body["note"]["id"], note.env.id);
        assert_eq!(all(&p, "note.assign").len(), 2);
    }
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_legacy_note_can_finish_in_another_evt_without_claiming_its_next_turn() {
    use super::super::landing::restored::remake;
    for (remade, started) in [(false, false), (true, true), (true, false)] {
        let (p, unit, ctx) = writing(&["claude-a"]).await;
        let answering = p.answer_requests(&unit).await;
        let original = legacy_request(&p, &ctx).await;
        read_again(&p, &ctx, "claude-a").await;
        let reset = resets(&p, &ctx).await.remove(0);
        stopped(&p, &ctx, &reset, "evt.coordinator.decision", 0).await;
        let note = all(&p, "note.assign").remove(0);
        let route = note.env.about.as_ref().unwrap().step.as_ref().unwrap();
        let scope = route.strip_prefix("route-quota-60-").unwrap();
        assert_eq!(scope.len(), 16);
        assert_eq!(note.env.id, format!("assign-quota-60-{scope}"));
        assert!(decisions(&p, "assign").is_empty());

        if remade {
            remake(&p);
            // With the start delivered, the old decision precedes B:60.
            // Otherwise B:60 itself finishes the old decision first.
            if started {
                upgrade(&p, 18);
                let start = turn(&p, "started", "quota-2", |m| {
                    m.body["started_at"] = json!("20261205T043000Z");
                    m.body["account"] = json!("claude-a");
                    m.body["notes"][0]["id"] = json!(note.env.id);
                });
                play(&ctx, &start).await;
            }
            upgrade(&p, 58);
            let next = failed(&p, "quota-2-end", |m| {
                on_quota(m, "claude-a");
                m.body["id"] = json!("20261220T100000Z-host-a-quota-2");
                m.body["notes"] = json!([{"kind":"assign","id":note.env.id}]);
            });
            assert_eq!(next.place.seq, 60);
            play(&ctx, &next).await;
            play(&ctx, &next).await;
        } else {
            // A genuine redelivery in A still finds the unmarked decision.
            play(&ctx, &reset).await;
            play(&ctx, &original).await;
            let stored = ctx.hub.fetch(&original.env.id).await.unwrap().unwrap();
            assert_eq!(stored.accepted_at(), note.accepted_at());
            play(&ctx, &stored).await;
        }
        let steps = decisions(&p, "assign");
        let expected = if remade { 2 } else { 1 };
        assert_eq!(steps.len(), expected);
        assert_eq!(all(&p, "note.assign").len(), expected);
        assert_eq!(&steps[0].env.id, route);
        if remade {
            assert_eq!(steps[0].place.seq < 60, started);
            assert_ne!(&steps[1].env.id, route);
            assert_ne!(steps[1].body["note"]["id"], note.env.id);
        }
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn quota_retries_at_the_same_place_in_two_evts_have_distinct_notes() {
    use super::super::landing::restored::remake;
    let (p, unit, ctx) = writing(&["claude-a"]).await;
    let answering = p.answer_requests(&unit).await;
    read_again(&p, &ctx, "claude-a").await;
    upgrade(&p, 58);
    play(&ctx, &author_ran_out(&p)).await;
    let first = decisions(&p, "assign").remove(0);
    remake(&p);
    upgrade(&p, 58);
    let next = failed(&p, "quota-2", |m| {
        on_quota(m, "claude-a");
        m.body["notes"] = json!([{"kind":"assign","id":first.body["note"]["id"]}]);
    });
    for _ in 0..2 {
        play(&ctx, &next).await;
    }
    let steps = decisions(&p, "assign");
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].body["trigger"], first.body["trigger"]);
    assert_ne!(steps[0].env.id, first.env.id);
    assert_eq!(all(&p, "note.assign").len(), 2);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_turn_in_a_new_evt_consumes_the_pending_request() {
    use super::super::landing::restored::remake;
    let (p, unit, ctx) = writing(&["claude-a"]).await;
    let answering = p.answer_requests(&unit).await;
    upgrade(&p, 58);
    play(&ctx, &author_ran_out(&p)).await;
    assert_eq!(waiting(&ctx).await, 1);
    remake(&p);
    upgrade(&p, 18);
    play(&ctx, &turn_started(&p)).await;
    assert_eq!(waiting(&ctx).await, 0);
    assert!(all(&p, "note.assign").is_empty());
    assert!(answering.findings().is_empty());
}

/// Another note started a turn, so the session goes on without this one.
#[tokio::test]
async fn an_implementor_that_went_on_is_not_asked_again() {
    let (p, unit, ctx) = writing(&["claude-a"]).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &author_ran_out(&p)).await;
    assert_eq!(waiting(&ctx).await, 1);
    play(&ctx, &turn_started(&p)).await;
    assert_eq!(waiting(&ctx).await, 0);
    read_again(&p, &ctx, "claude-a").await;
    assert!(resets(&p, &ctx).await.is_empty());
    assert!(all(&p, "note.assign").is_empty());
    assert!(answering.findings().is_empty());
}

/// The bridge takes no other host while a push is owed on the first.
#[tokio::test]
async fn an_owed_push_keeps_the_implementor_on_its_host() {
    let (p, unit, ctx) = writing(&["claude-a", "codex-b"]).await;
    let answering = p.answer_requests(&unit).await;
    let end = author_ran_out(&p);
    let own = json!({"id":"end-1","published":true,"owed":{"host":"host-a"},"body":end.body});
    revise(&p, "bridge.host-a", IMPL, |d| d["turns"] = json!([own])).await;
    play(&ctx, &end).await;
    assert!(binds(&p).is_empty());

    revise(&p, "bridge.host-a", IMPL, |d| {
        d["turns"][0]["owed"]["done"] = json!({"published":true});
    })
    .await;
    let done = turn(&p, "round-end-done", "done-1", |m| {
        m.body["binding"] = json!(1);
    });
    play(&ctx, &done).await;
    let bound = binds(&p);
    assert_eq!((bound.len(), all(&p, "note.assign").len()), (1, 1));
    assert_eq!(bound[0].body["account"], "codex-b");
    assert!(answering.findings().is_empty());
}

/// Each offer of room tries the stopped tasks first (#4239).
#[tokio::test]
async fn a_silent_bridge_leaves_the_implementor_that_ran_out_for_later() {
    use hgl_ai_kit::Level;
    let (mut p, unit, ctx) = writing(&["claude-a", "claude-b"]).await;
    let end = author_ran_out(&p);
    assert_eq!(
        with_silence(service(), &p, &ctx, &end, "host-a").await,
        Handled::Done
    );
    assert_eq!(binds(&p).len(), 1);
    let (level, detail) = open_binds(&ctx).await;
    assert_eq!(level, Level::Warn);
    assert!(detail.contains("demo#12: the bridge of host-a"), "{detail}");
    let offer = |id: &str| {
        let mut m = changed(0);
        m.env.id = id.into();
        inject(&p, &mut m);
        m
    };
    // The bind is not due yet, and then it is.
    let early = offer("rules-early");
    assert_eq!(
        with_silence(service(), &p, &ctx, &early, "host-a").await,
        Handled::Done
    );
    assert_eq!(binds(&p).len(), 1);
    p.clock.advance(chrono::Duration::seconds(300));
    let late = offer("rules-late");
    assert_eq!(
        with_silence(service(), &p, &ctx, &late, "host-a").await,
        Handled::Done
    );
    assert_eq!(binds(&p).len(), 2);
    assert!(all(&p, "note.assign").is_empty());

    p.clock.advance(chrono::Duration::seconds(300));
    let due = binds_due(&p, &ctx, 1).await.remove(0);
    let answering = p.answer_requests(&unit).await;
    for _ in 0..2 {
        play(&ctx, &due).await;
        assert_eq!(all(&p, "note.assign").len(), 1);
    }
    let bound = binds(&p);
    assert_eq!(bound.len(), 3);
    assert!(bound.iter().all(|b| b.body == bound[0].body));
    assert_eq!(open_binds(&ctx).await.0, Level::Ok);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// The event that offers the room makes the pick itself.
#[tokio::test]
async fn an_offer_asks_a_silent_bridge_once_for_the_pick_it_makes() {
    let (p, _, ctx) = writing(&["claude-a"]).await;
    play(&ctx, &author_ran_out(&p)).await;
    assert!(binds(&p).is_empty());
    revise(&p, "rules", "doc.rules.rules", |r| {
        let row = r["mix"].as_array_mut().unwrap().last_mut().unwrap();
        row["models"][0]["accounts"] = json!(["claude-a", "claude-b"]);
    })
    .await;
    let mut offer = changed(0);
    offer.env.id = "rules-offer".into();
    inject(&p, &mut offer);
    let outcome = with_silence(service(), &p, &ctx, &offer, "host-a").await;
    assert_eq!(outcome, Handled::Done);
    assert_eq!(binds(&p).len(), 1);
}

/// The end of another task, which reads every seat and then offers the room.
pub(super) fn end_of_another(p: &Player) -> Message {
    let mut m = event("forge/evt.forge.issue.v1.examples/ok/labelled", 0);
    m.env.id = "closed-55".into();
    m.env.about.as_mut().unwrap().repo = Some("demo".into());
    m.body = json!({"kind":"issue-closed","number":55,"closed_at":"2026-12-20T09:00:00Z"});
    inject(p, &mut m);
    m
}

/// The owner is asked about this task while its first pick is made, so when the
/// questions are read already (#4854).
pub(super) fn asked_at_pick(p: &Player, ctx: &Ctx, issue: u64) -> Ctx {
    let owner = p.connect("owner");
    let usage = |name: &str, _: &Value| name.starts_with("doc.usage.account.");
    altered::during(
        ctx,
        usage,
        Box::pin(async move {
            let thread = json!({"id":"q-0123abcd","kind":"question","title":"choice",
                "state":"open","seat":"triage","created_at":"20261224T080000Z",
                "updated_at":"20261224T080000Z","seq":1,"issue":format!("demo#{issue}")});
            let key = "doc.owner.thread.q-0123abcd";
            owner.doc_create(key, thread).await.unwrap();
        }),
    )
}

/// The tasks that wait for an answer of the owner.
pub(super) async fn held(ctx: &Ctx) -> Vec<Value> {
    let doc = ctx.hub.doc_get("doc.coordinator.held").await.unwrap();
    let held = doc.map(|d| d.value["held"].as_array().unwrap().clone());
    let held = held.unwrap_or_default().into_iter();
    held.map(|h| h["task"]["issue"].clone()).collect()
}

/// Each account has one place. The bridge of this bind's host gives it to the
/// worker of another task just before the questions are first looked at, so when the
/// seats are read already (#4854).
pub(super) async fn taken_at(p: &Player, ctx: &Ctx, bind: &Value) -> Ctx {
    revise(p, "rules", "doc.rules.rules", |r| {
        for a in r["accounts"].as_object_mut().unwrap().values_mut() {
            a["workers"] = json!(1);
        }
    })
    .await;
    let mut binding = bind.clone();
    binding.as_object_mut().unwrap().remove("worker");
    binding["number"] = json!(1);
    let bridge = p.connect(&format!("bridge.{}", bind["host"].as_str().unwrap()));
    let questions = |name: &str, _: &Value| name == "doc.owner.thread.";
    altered::during(
        ctx,
        questions,
        Box::pin(async move {
            let doc = json!({"seat":{"kind":"worker","role":"impl","repo":"other","issue":88},
                "repo":"other","issue":88,"bindings":[binding]});
            let key = "doc.bridge.seat.worker.impl.other.88";
            bridge.doc_create(key, doc).await.unwrap();
        }),
    )
}

/// Offer the reviews to `codex-c` too, which has the readings of `codex-b`.
pub(super) async fn another_reviewer(p: &Player, ctx: &Ctx) {
    add_account(p, ctx, "codex-b", "codex-c").await;
    revise(p, "rules", "doc.rules.rules", |r| {
        for offer in r["mix"][0]["models"].as_array_mut().unwrap() {
            offer["accounts"] = json!(["codex-b", "codex-c"]);
        }
    })
    .await;
}

#[tokio::test]
async fn a_review_that_ran_out_is_picked_for_by_a_new_reading() {
    let mut bind = Value::Null;
    for since in ["nothing", "a place", "a question"] {
        let (p, unit, mut ctx, first) = reviewing(false).await;
        let answering = p.answer_requests(&unit).await;
        give(&ctx, &review_ran_out(&p, &first)).await;
        assert_eq!((binds(&p).len(), asks(&p).len()), (1, 1));
        another_reviewer(&p, &ctx).await;
        let end = end_of_another(&p);
        if since == "a place" {
            ctx = taken_at(&p, &ctx, &bind).await;
        } else if since == "a question" {
            ctx = asked_at_pick(&p, &ctx, 12);
        }
        give(&ctx, &end).await;
        let sent = 1 + usize::from(since == "nothing");
        assert_eq!((binds(&p).len(), asks(&p).len()), (sent, sent));
        bind = binds(&p).pop().unwrap().body;
        let waits = held(&ctx).await;
        assert_eq!(!waits.is_empty(), since == "a question");
        assert!(answering.findings().is_empty());
    }
}

/// The next account's one place goes to another task after the seats were read, or
/// the owner is asked after the questions were.
#[tokio::test]
async fn an_implementor_that_ran_out_is_picked_for_by_a_new_reading() {
    let mut bind = Value::Null;
    for since in ["nothing", "a place", "a question"] {
        let (p, unit, mut ctx) = writing(&["claude-a"]).await;
        play(&ctx, &author_ran_out(&p)).await;
        revise(&p, "rules", "doc.rules.rules", |r| {
            let row = r["mix"].as_array_mut().unwrap().last_mut().unwrap();
            row["models"][0]["accounts"] = json!(["claude-a", "claude-b"]);
        })
        .await;
        let answering = p.answer_requests(&unit).await;
        let end = end_of_another(&p);
        if since == "a place" {
            ctx = taken_at(&p, &ctx, &bind).await;
        } else if since == "a question" {
            ctx = asked_at_pick(&p, &ctx, 12);
        }
        play(&ctx, &end).await;
        assert_eq!(binds(&p).len(), usize::from(since == "nothing"));
        if since == "nothing" {
            bind = binds(&p)[0].body.clone();
            assert_eq!(bind["account"], "claude-b");
        }
        let waits = held(&ctx).await;
        assert_eq!(!waits.is_empty(), since == "a question");
        assert!(answering.findings().is_empty());
    }
}

/// The settings only follow the repository (#3110). The request of a turn that
/// ran out or crashed is kept, and goes out once they serve it.
#[tokio::test]
async fn a_followed_repository_holds_back_the_request_of_a_failed_turn() {
    for quota in [true, false] {
        let (p, unit, ctx) = writing(&["claude-a", "claude-b"]).await;
        let answering = p.answer_requests(&unit).await;
        let end = if quota {
            author_ran_out(&p)
        } else {
            failed(&p, "crash-1", |_| ())
        };
        for m in [&end, &end, &offer(&p, "rules-1")] {
            assert_eq!(follows().handle(&ctx, m).await, Handled::Done);
            assert!(all(&p, "note.assign").is_empty(), "{quota}");
            assert!(binds(&p).is_empty(), "{quota}");
            assert_eq!(waiting(&ctx).await, 0, "{quota}");
        }
        let served = offer(&p, "rules-2");
        for _ in 0..2 {
            give(&ctx, &served).await;
            assert_eq!(all(&p, "note.assign").len(), 1, "{quota}");
            // Only the spent account makes way for another.
            assert_eq!(binds(&p).len(), usize::from(quota), "{quota}");
        }
        assert!(answering.findings().is_empty());
    }
}

/// The end of the turn cannot be judged yet, and its request is not lost.
#[tokio::test]
async fn a_request_that_ran_out_outlives_a_bad_seat_document() {
    for (field, bad) in [
        ("bindings", json!("none")),
        ("seat", json!("none")),
        ("turns", json!("none")),
    ] {
        let (p, unit, ctx) = writing(&["claude-a", "claude-b"]).await;
        let answering = p.answer_requests(&unit).await;
        let mut good = Value::Null;
        revise(&p, "bridge.host-a", IMPL, |d| {
            good = std::mem::replace(&mut d[field], bad);
        })
        .await;
        let end = author_ran_out(&p);
        for _ in 0..2 {
            play(&ctx, &end).await;
            assert!(binds(&p).is_empty(), "{field}");
        }
        assert_eq!(open_binds(&ctx).await.0, hgl_ai_kit::Level::Warn);

        revise(&p, "bridge.host-a", IMPL, |d| {
            d[field] = if good.is_null() { json!([]) } else { good };
        })
        .await;
        p.clock.advance(chrono::Duration::seconds(300));
        let due = binds_due(&p, &ctx, 1).await.remove(0);
        for _ in 0..2 {
            play(&ctx, &due).await;
            let bound = binds(&p);
            assert_eq!((bound.len(), all(&p, "note.assign").len()), (1, 1));
            assert_eq!(bound[0].body["account"], "claude-b", "{field}");
        }
        assert_eq!(open_binds(&ctx).await.0, hgl_ai_kit::Level::Ok);
        assert!(answering.findings().is_empty());
    }
}
