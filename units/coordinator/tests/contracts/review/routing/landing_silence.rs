//! A lander that does not answer holds back its own asks alone (#3407).
use super::*;
use hgl_ai_kit::{Clock, Level};

fn again(p: &Player) -> Vec<Message> {
    let mut found = decisions(p, "again");
    found.retain(|m| m.body["rule"] == "land-again");
    found
}
async fn listed(ctx: &Ctx) -> Value {
    let doc = ctx.hub.doc_get("doc.coordinator.asks").await.unwrap();
    doc.unwrap().value
}
async fn health(ctx: &Ctx) -> (Level, String) {
    let mut checks = lands().checks(ctx).await;
    checks.retain(|c| c.name == "land-asks");
    let check = checks.pop().unwrap();
    (check.level, check.detail)
}
/// Every try of an ask, with those that the hub takes for a repeat.
pub(crate) fn tries(p: &Player) -> Vec<String> {
    let mut calls = p.hub.sent_calls();
    calls.retain(|(subject, _)| subject.starts_with("req.lander.land"));
    calls.into_iter().map(|(_, id)| id).collect()
}

/// Handle this while the lander is silent: one wait for its reply at most.
pub(crate) async fn unheard(p: &Player, ctx: &Ctx, m: &Message) {
    unheard_by(p, ctx, m, 1).await;
}
/// The same with asks of this many repositories: one wait for each.
async fn unheard_by(p: &Player, ctx: &Ctx, m: &Message, repos: usize) {
    let sent = tries(p).len();
    let d = lands();
    let mut turn = std::pin::pin!(d.handle(ctx, m));
    for n in 0..repos {
        tokio::select! {
            biased;
            end = &mut turn => panic!("{end:?}"),
            _ = p.hub.until(|_| tries(p).len() > sent + n) => (),
        }
        p.clock.advance(chrono::Duration::seconds(30));
    }
    assert_eq!(turn.await, Handled::Done);
    assert_eq!(tries(p).len(), sent + repos);
}
/// Run the coordinator's watch until it has published this many wakes.
pub(super) async fn watched(p: &Player, ctx: &Ctx, n: usize) -> Vec<Message> {
    let watch = tokio::spawn(hgl_ai_coordinator::watch(
        ctx.hub.clone(),
        Default::default(),
        Default::default(),
    ));
    p.hub.until(|_| again(p).len() >= n).await;
    watch.abort();
    again(p)
}

#[tokio::test]
async fn a_silent_lander_costs_one_wait_per_repository_and_every_other_task_goes_on() {
    let (mut p, unit, ctx, answering) = eligible(None).await;
    drop(answering);
    // One event makes three changes of two repositories eligible. The lander is
    // not running.
    unheard_by(&p, &ctx, &changed(50), 2).await;
    let first: Vec<_> = asked(&p).iter().map(|m| on(m).0.unwrap()).collect();
    assert_eq!(first, [13, 14]);
    // All three are decided, and the second of one repository waits without an ask.
    assert_eq!(decisions(&p, "land").len(), 3);
    assert_eq!(listed(&ctx).await["asks"].as_array().unwrap().len(), 3);
    let (level, detail) = health(&ctx).await;
    assert_eq!(level, Level::Warn);
    assert!(detail.contains("3 waiting"), "{detail}");

    // Events of these and other tasks are handled with no further wait.
    labels(&p, &ctx, 51, "demo", 15, "ordinary").await;
    give(&ctx, &changed(52)).await;
    assert_eq!(tries(&p).len(), 2);

    // After a restart, at the time set, the first one probes for its repository.
    p.clock.advance(RETRY);
    let woken = watched(&p, &ctx, 3).await;
    let tasks: Vec<_> = woken.iter().map(|m| on(m).0.unwrap()).collect();
    assert_eq!(tasks, [13, 12, 14]);
    unheard(&p, &ctx, &woken[0]).await;
    give(&ctx, &woken[1]).await;
    unheard(&p, &ctx, &woken[2]).await;
    assert_eq!(tries(&p).len(), 4);

    // The lander is back: each ask goes out under its first id.
    let answering = p.answer_requests(&unit).await;
    p.clock.advance(RETRY);
    for m in &watched(&p, &ctx, 6).await[3..] {
        give(&ctx, m).await;
    }
    let mut ids = tries(&p);
    assert_eq!(ids.len(), 7);
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 3);
    assert_eq!(decisions(&p, "land").len(), 3);
    assert_eq!(listed(&ctx).await["asks"], json!([]));
    assert_eq!(health(&ctx).await.0, Level::Ok);
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn an_ask_that_the_lander_took_late_needs_no_other_try() {
    let (mut p, unit, ctx, _) = unanswered().await;
    let first = asked(&p)[0].clone();
    // It takes the request once it runs, and says so by its own event.
    queue(&p, Some(&first)).await;
    let mut said = names(status(8, MAIN), &first.env.id);
    said.env.about.as_mut().unwrap().pr = Some(34);
    said.body["pr"] = json!(34);
    give(&ctx, &said).await;
    let land = row::saved(&ctx).await["routing"]["land"].clone();
    assert_eq!(land["state"], "Queued");
    assert_eq!(listed(&ctx).await["asks"], json!([]));
    assert_eq!(asked(&p).len(), 1);
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_renewal_waits_for_the_ended_entry_by_the_timer() {
    let (mut p, unit, ctx, answering) = queued(carries).await;
    let first = asked(&p)[0].clone();
    let no = no_gate(42);
    give(&ctx, &re(&p, no)).await;
    // The ended entry is still listed, and no event tells when it leaves.
    due(&p, &ctx, 46).await;
    assert_eq!(asked(&p).len(), 1);
    assert_eq!(health(&ctx).await.0, Level::Ok);
    queue(&p, None).await;
    p.clock.advance(RETRY);
    let woken = watched(&p, &ctx, 1).await;
    give(&ctx, &woken[0]).await;
    let sent = asked(&p);
    assert_eq!(sent.len(), 2);
    assert_ne!(sent[1].env.id, first.env.id);
    assert_eq!(listed(&ctx).await["asks"], json!([]));
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn a_cut_before_the_wait_is_saved_asks_again_and_saves_it() {
    let (p, _, ctx, m) = issue_12().await;
    p.hub.cut("doc.coordinator.asks", 0);
    let d = lands();
    let (cut, ()) = tokio::join!(d.handle(&ctx, &m), async {
        p.hub.until(|_| !asked(&p).is_empty()).await;
        p.clock.advance(chrono::Duration::seconds(30));
    });
    assert!(matches!(cut, Handled::Stuck(_)), "{cut:?}");
    let saved = ctx.hub.doc_get("doc.coordinator.asks").await.unwrap();
    assert!(saved.is_none());
    unheard(&p, &ctx, &m).await;
    let sent = tries(&p);
    assert_eq!((sent.len(), &sent[0]), (2, &sent[1]));
    assert_eq!(listed(&ctx).await["asks"].as_array().unwrap().len(), 1);
    assert_eq!(decisions(&p, "land").len(), 1);
}

#[tokio::test]
async fn the_time_to_the_next_try_follows_the_host_file() {
    let file = HostFile::new("landing-retry");
    file.set("land_ask_seconds = 7\nland_retry_seconds = 60");
    let (p, _, ctx, m) = issue_12().await;
    let d = file.start(lands());
    let (end, ()) = tokio::join!(d.handle(&ctx, &m), async {
        p.hub.until(|_| !asked(&p).is_empty()).await;
        p.clock.advance(chrono::Duration::seconds(7));
    });
    assert_eq!(end, Handled::Done);
    let at = listed(&ctx).await["asks"][0]["at"].clone();
    let at: hgl_ai_kit::Time = serde_json::from_value(at).unwrap();
    assert_eq!(at - p.clock.now(), chrono::Duration::seconds(60));
}

fn fault() -> Reply {
    let mut fault = Reply::refused("the hub is away");
    fault.value = Some(json!({"again":true}));
    fault
}

#[tokio::test]
async fn no_other_event_tries_a_fault_again_before_its_time() {
    let (mut p, unit, ctx, m) = issue_12().await;
    p.fixtures = p.fixtures.reply("req.lander.land.v1", fault());
    let _answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let due = listed(&ctx).await["asks"][0]["at"].clone();
    p.clock.advance(chrono::Duration::seconds(299));
    for seq in [50, 51] {
        give(&ctx, &changed(seq)).await;
        assert_eq!(tries(&p).len(), 1);
        assert_eq!(listed(&ctx).await["asks"][0]["at"], due);
        // Still one fault.
        assert_eq!(health(&ctx).await.0, Level::Ok);
    }
    p.clock.advance(chrono::Duration::seconds(1));
    give(&ctx, &changed(52)).await;
    assert_eq!(tries(&p).len(), 2);
    assert_eq!(health(&ctx).await.0, Level::Warn);
}

#[tokio::test]
async fn one_fault_after_a_silence_is_no_news() {
    let (mut p, unit, ctx, _) = unanswered().await;
    assert_eq!(health(&ctx).await.0, Level::Warn);
    p.fixtures = p.fixtures.reply("req.lander.land.v1", fault());
    let _answering = p.answer_requests(&unit).await;
    p.clock.advance(RETRY);
    give(&ctx, &watched(&p, &ctx, 1).await[0]).await;
    assert_eq!(tries(&p).len(), 2);
    assert_eq!(health(&ctx).await.0, Level::Ok);
}

#[tokio::test]
async fn a_fault_of_the_lander_is_tried_again_and_nobody_is_told() {
    let (mut p, unit, ctx, m) = issue_12().await;
    p.fixtures = p.fixtures.reply("req.lander.land.v1", fault());
    let answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    let land = row::saved(&ctx).await["routing"]["land"].clone();
    assert_eq!(land["state"], "Asking");
    // One is no news: a push that is under way refuses an ask as well.
    assert_eq!(health(&ctx).await.0, Level::Ok);
    p.clock.advance(RETRY);
    give(&ctx, &watched(&p, &ctx, 1).await[0]).await;
    let (level, detail) = health(&ctx).await;
    assert_eq!(level, Level::Warn);
    assert!(detail.contains("could not take"), "{detail}");
    drop(answering);

    p.fixtures = p.fixtures.reply("req.lander.land.v1", Reply::accepted());
    let answering = p.answer_requests(&unit).await;
    p.clock.advance(RETRY);
    give(&ctx, &watched(&p, &ctx, 2).await[1]).await;
    let land = row::saved(&ctx).await["routing"]["land"].clone();
    assert_eq!(land["state"], "Queued");
    // The lander keeps its answer to an id, so each try has its own.
    let mut ids = tries(&p);
    assert_eq!(land["request"], json!(ids[2]));
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 3);
    // The row keeps one entry for all of them.
    let known = row::saved(&ctx).await["refusals"]["asked"].clone();
    assert_eq!(known.as_object().unwrap().len(), 1, "{known}");
    assert_eq!(decisions(&p, "land").len(), 1);
    assert!(decisions(&p, "escalate").is_empty());
    assert_eq!(listed(&ctx).await["asks"], json!([]));
    assert_eq!(health(&ctx).await.0, Level::Ok);
    assert!(answering.findings().is_empty());
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn repeated_late_lander_replies_keep_the_request_and_show_the_wait() {
    let (mut p, unit, ctx, m) = issue_12().await;
    let late = Reply::refused("late: received after its until");
    p.fixtures = p.fixtures.reply("req.lander.land.v1", late);
    let _answering = p.answer_requests(&unit).await;
    give(&ctx, &m).await;
    p.clock.advance(RETRY);
    give(&ctx, &changed(50)).await;
    let ids = tries(&p);
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], ids[1]);
    let (level, detail) = health(&ctx).await;
    assert_eq!(level, Level::Warn, "{detail}");
    for word in ["demo#12", "300s", "late"] {
        assert!(detail.contains(word), "{detail}");
    }
}
