//! Room that no end of a task makes: an allowance that is back, a helper's
//! finished ask, and a first bind that the bridge refused (#2994).
use super::review::routing::altered::idling;
use super::room::{assigned, end, label, roomy};
use super::*;
use hgl_ai_kit::clock::utc_stamp;

const HOUR: chrono::Duration = chrono::Duration::hours(1);
const WAITS: &str = "doc.coordinator.allowances";

fn resets(p: &Player) -> Vec<Message> {
    let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    sent.filter(|m| m.body["rule"] == "allowance-reset")
        .collect()
}

fn binds(p: &Player) -> usize {
    let mut sent = p.hub.sent_calls();
    sent.retain(|(subject, _)| subject.starts_with("req.bridge.bind"));
    sent.len()
}

async fn waiting(ctx: &Ctx) -> Vec<Value> {
    let doc = ctx.hub.doc_get(WAITS).await.unwrap();
    let waits = doc.map(|d| d.value["waits"].as_array().unwrap().clone());
    waits.unwrap_or_default()
}

/// Edit each account's reading.
async fn readings(p: &Player, ctx: &Ctx, edit: impl Fn(&mut Value)) {
    for key in ctx.hub.doc_keys("doc.usage.account.").await.unwrap() {
        revise(p, "usage", &key, &edit).await;
    }
}

fn clear(r: &mut Value) {
    r.as_object_mut().unwrap().remove("limit_reached");
}

/// Every account is spent, by a window that resets in an hour or by a limit
/// that only a reading clears. Tasks 2385 and 77 wait, and N is `n`.
async fn spent(n: u64, timed: bool) -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, m) = setup().await;
    roomy(&p, n).await;
    let now = ctx.hub.clock().now();
    readings(&p, &ctx, |r| {
        if timed {
            r["exhaustion"] = json!([{"scope":"all","window":"5h",
                "observed_at":utc_stamp(now),"resets_at":utc_stamp(now + HOUR)}]);
        } else {
            r["limit_reached"] = json!("primary");
        }
    })
    .await;
    let other = label(&p, &m, 2, ("hgl-ai", 77)).await;
    for m in [&m, &other] {
        assert_eq!(dispatch().handle(&ctx, m).await, Handled::Done);
    }
    assert_eq!(assigned(&p), Vec::<u64>::new());
    assert_eq!(waiting(&ctx).await.len(), 2);
    assert_eq!(super::room::waits_for(&p), ["allowance", "allowance"]);
    (p, unit, ctx, m)
}

/// The one decision that the watcher publishes after this change.
async fn reset(p: &Player, ctx: &Ctx, change: impl Future<Output = ()>) -> Message {
    let watch = tokio::spawn(hgl_ai_coordinator::watch(
        ctx.hub.clone(),
        Default::default(),
        Default::default(),
    ));
    change.await;
    p.hub.until(|_| !resets(p).is_empty()).await;
    watch.abort();
    resets(p).remove(0)
}

#[tokio::test]
async fn an_allowance_that_is_back_starts_each_waiting_task_once() {
    for timed in [true, false] {
        let (mut p, unit, ctx, _) = spent(2, timed).await;
        let answering = p.answer_requests(&unit).await;
        // Nothing is back yet.
        hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
        assert!(resets(&p).is_empty());
        let wake = reset(&p, &ctx, async {
            if timed {
                p.clock.advance(HOUR);
            } else {
                readings(&p, &ctx, clear).await;
            }
        })
        .await;
        for _ in 0..2 {
            assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
            assert_eq!(assigned(&p), [2385, 77], "{timed}");
        }
        assert_eq!(waiting(&ctx).await, Vec::<Value>::new());
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn an_allowance_gives_the_one_place_to_the_first_and_an_end_to_the_next() {
    let (p, unit, ctx, m) = spent(1, false).await;
    let answering = p.answer_requests(&unit).await;
    let wake = reset(&p, &ctx, readings(&p, &ctx, clear)).await;
    assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    assert_eq!(assigned(&p), [2385]);
    // The other waits for a place now, and for no allowance.
    assert_eq!(waiting(&ctx).await, Vec::<Value>::new());
    let end = end(&m, 101, true);
    assert_eq!(dispatch().handle(&ctx, &end).await, Handled::Done);
    assert_eq!(assigned(&p), [2385, 77]);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_reset_that_does_not_help_is_tried_once_until_the_next() {
    let (p, unit, ctx, _) = spent(2, false).await;
    let answering = p.answer_requests(&unit).await;
    let look = async || {
        hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
        resets(&p).len()
    };
    let wake = reset(&p, &ctx, readings(&p, &ctx, clear)).await;
    // It is spent again before the coordinator comes to the decision.
    readings(&p, &ctx, |r| r["limit_reached"] = json!("primary")).await;
    assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    assert_eq!(assigned(&p), Vec::<u64>::new());
    assert_eq!(waiting(&ctx).await.len(), 2);
    let before = resets(&p).len();
    for _ in 0..2 {
        assert_eq!(look().await, before);
    }
    readings(&p, &ctx, clear).await;
    assert_eq!(look().await, before + 1);
    let again = resets(&p).pop().unwrap();
    assert_eq!(dispatch().handle(&ctx, &again).await, Handled::Done);
    assert_eq!(assigned(&p), [2385, 77]);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_task_that_left_the_queue_while_it_waited_does_not_start() {
    let (p, unit, ctx, m) = spent(2, false).await;
    let answering = p.answer_requests(&unit).await;
    // One is closed, and the other is blocked or has lost its label.
    let closed = end(&m, 50, false);
    assert_eq!(dispatch().handle(&ctx, &closed).await, Handled::Done);
    assert_eq!(waiting(&ctx).await.len(), 1);
    revise(&p, "state", "doc.state.task.hgl-ai.77", |r| {
        r.as_object_mut().unwrap().remove("queue");
    })
    .await;
    let wake = reset(&p, &ctx, readings(&p, &ctx, clear)).await;
    assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    assert_eq!(assigned(&p), Vec::<u64>::new());
    assert_eq!(waiting(&ctx).await, Vec::<Value>::new());
    assert_eq!(binds(&p), 0);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_cut_at_the_reset_assigns_each_task_once() {
    let mut cuts = 0;
    for point in [
        "doc.coordinator.pool",
        WAITS,
        "evt.coordinator.decision",
        "req.bridge.bind",
        IMPL_INBOX,
    ] {
        for after in 0.. {
            let (p, unit, ctx, _) = spent(2, false).await;
            let answering = p.answer_requests(&unit).await;
            let wake = reset(&p, &ctx, readings(&p, &ctx, clear)).await;
            p.hub.cut(point, after);
            let first = dispatch().handle(&ctx, &wake).await;
            if first == Handled::Done {
                break;
            }
            cuts += 1;
            assert!(matches!(first, Handled::Stuck(_)), "{point} {after}");
            assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
            assert_eq!(assigned(&p), [2385, 77], "{point} {after}");
            assert_eq!(waiting(&ctx).await, Vec::<Value>::new());
            let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
            let decided = sent.filter(|m| m.body["action"] == "assign").count();
            assert_eq!(decided, 2, "{point} {after}");
            assert!(answering.findings().is_empty());
        }
    }
    assert!(cuts >= 7, "{cuts}");
}

/// The label's own bind has no other event that would try it again.
#[tokio::test]
async fn a_first_bind_that_is_refused_is_tried_once_at_each_later_room() {
    let (mut p, unit, ctx, m) = setup().await;
    roomy(&p, 1).await;
    let refused = Reply::refused("tree in use");
    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", refused);
    let answering = p.answer_requests(&unit).await;
    let first = dispatch().handle(&ctx, &m).await;
    assert_eq!(first, Handled::Refused("tree in use".into()));
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_eq!(binds(&p), 1);

    let mut other = end(&m, 50, false);
    other.body["number"] = json!(66);
    for _ in 0..2 {
        assert_eq!(dispatch().handle(&ctx, &other).await, Handled::Done);
        assert_eq!(binds(&p), 2);
    }
    drop(answering);

    p.fixtures = p.fixtures.reply("req.bridge.bind.v1", Reply::done());
    let _answering = p.answer_requests(&unit).await;
    let changed = example("rules/evt.rules.changed.v1.examples/ok/set.json");
    let changed = serde_json::to_vec(&changed).unwrap();
    let changed = Message::decode(&changed, Place::new("EVT", 51)).unwrap();
    for _ in 0..2 {
        assert_eq!(dispatch().handle(&ctx, &changed).await, Handled::Done);
        assert_eq!(assigned(&p), [2385]);
        assert_eq!(binds(&p), 3);
    }
}

#[tokio::test]
async fn a_finished_ask_gives_its_place_on_the_account_to_a_waiting_task() {
    for role in ["debug", "test"] {
        let (p, unit, ctx, m) = setup().await;
        let hub = ctx.hub.as_ref();
        let answering = p.answer_requests(&unit).await;
        let (helper, _, done) = bound_helpers(&p, &ctx, &m, role).await;
        let ask = done.body["ask"].as_str().unwrap();
        dispatch().reserve_ask(hub, &helper, ask).await.unwrap();
        dispatch().open_ask(hub, &helper, ask).await.unwrap();
        helper_limits(&p, 2, 2).await;
        let mut next = next_task(&p, &m).await;
        try_start(&p, &ctx, &mut next, Some("account limit")).await;
        assert_eq!(assigned(&p), [2385]);
        for _ in 0..2 {
            assert_eq!(dispatch().handle(&ctx, &done).await, Handled::Done);
            assert_eq!(assigned(&p), [2385, 1234], "{role}");
        }
        assert!(answering.findings().is_empty());
    }
}

/// With no usage document at all, no key of one can be listed.
#[tokio::test]
async fn the_first_reading_of_all_starts_the_waiting_task() {
    // The bridges' events come before the label, or after usage has them.
    for early in [true, false] {
        let (p, unit, ctx, m) = setup().await;
        roomy(&p, 2).await;
        let answering = p.answer_requests(&unit).await;
        let usage = p.connect("usage");
        let mut docs = Vec::new();
        let mut events = Vec::new();
        for key in ctx.hub.doc_keys("doc.usage.account.").await.unwrap() {
            let doc = usage.doc_get(&key).await.unwrap().unwrap();
            usage.doc_delete(&key, doc.revision).await.unwrap();
            let mut e = example("bridge/evt.bridge.account.v1.examples/ok/claude.json");
            let host = doc.value["host"].as_str().unwrap();
            e["env"]["sender"] = json!(format!("bridge.{host}"));
            e["env"]["id"] = json!(format!("reading-{}", docs.len()));
            for field in ["host", "login", "user", "runtime", "account"] {
                e["body"][field] = doc.value[field].clone();
            }
            let place = Place::new("EVT", 60 + docs.len() as u64);
            events.push(Message::decode(&serde_json::to_vec(&e).unwrap(), place).unwrap());
            docs.push((key, doc.value));
        }
        let hear = async || {
            for e in &events {
                assert_eq!(dispatch().handle(&ctx, e).await, Handled::Done);
            }
        };
        if early {
            hear().await;
        }
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        assert_eq!(waiting(&ctx).await.len(), 1);
        let (watching, idle) = idling(&ctx, WAITS);
        let wake = reset(&p, &watching, async {
            // The watcher has looked and found no document. From here only a
            // watch, or a change of the list, makes it look again.
            idle.notified().await;
            for (key, doc) in &docs {
                usage.doc_create(key, doc.clone()).await.unwrap();
            }
            if !early {
                hear().await;
            }
        })
        .await;
        assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
        assert_eq!(assigned(&p), [2385], "{early}");
        assert_eq!(waiting(&ctx).await, Vec::<Value>::new());
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_full_n_leaves_no_task_waiting_for_an_allowance() {
    let (p, unit, ctx, m) = spent(1, false).await;
    let answering = p.answer_requests(&unit).await;
    for (seq, issue) in [(3, 66), (4, 55)] {
        let m = label(&p, &m, seq, ("hgl-ai", issue)).await;
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    }
    assert_eq!(waiting(&ctx).await.len(), 4);
    let wake = reset(&p, &ctx, readings(&p, &ctx, clear)).await;
    for _ in 0..2 {
        assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
        assert_eq!(assigned(&p), [2385]);
        // Also the two that the full N kept from being tried.
        assert_eq!(waiting(&ctx).await, Vec::<Value>::new());
    }
    let before = resets(&p).len();
    hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
    assert_eq!(resets(&p).len(), before);
    let end = end(&m, 101, true);
    assert_eq!(dispatch().handle(&ctx, &end).await, Handled::Done);
    assert_eq!(assigned(&p), [2385, 77]);
    assert_eq!(waiting(&ctx).await, Vec::<Value>::new());
    assert!(answering.findings().is_empty());
}

/// Each login of the rules, with its host.
const LOGINS: [(&str, &str); 3] = [
    ("host-a", "claude-a"),
    ("host-a", "claude-b"),
    ("host-b", "codex-b"),
];

async fn logins(ctx: &Ctx, seq: u64, signed_in: bool) {
    for (n, (host, name)) in (seq..).zip(LOGINS) {
        let m = read_login(n, host, name, signed_in);
        assert_eq!(dispatch().handle(ctx, &m).await, Handled::Done);
    }
}

fn kept(p: &Player) -> usize {
    p.hub.stored().len()
}

/// The figures stay good throughout, and no guard names an account. Each event
/// has a dispatch of its own, so all that is known comes from the hub.
#[tokio::test]
async fn logins_that_are_signed_out_get_no_worker_until_they_are_signed_in() {
    let (mut p, unit, ctx, m) = setup().await;
    roomy(&p, 2).await;
    let answering = p.answer_requests(&unit).await;
    logins(&ctx, 10, false).await;
    let other = label(&p, &m, 2, ("hgl-ai", 77)).await;
    for m in [&m, &other] {
        assert_eq!(dispatch().handle(&ctx, m).await, Handled::Done);
    }
    assert_eq!((assigned(&p), binds(&p)), (vec![], 0));
    assert_eq!(waiting(&ctx).await.len(), 2);
    assert_eq!(super::room::waits_for(&p), ["owner", "owner"]);
    let parked = p.hub.stored().pop().unwrap().decode().unwrap();
    let why = parked.body["reason"].as_str().unwrap();
    assert!(why.contains("claude-a: signed-out"), "{why}");

    // The good figures wake nobody, and nor does another host's login.
    let before = kept(&p);
    hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
    for (n, (_, name)) in (20..).zip(LOGINS) {
        let m = read_login(n, "host-z", name, true);
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    }
    assert_eq!(kept(&p), before);

    logins(&ctx, 30, true).await;
    assert_eq!(assigned(&p), [2385, 77]);
    assert_eq!(waiting(&ctx).await, Vec::<Value>::new());
    // A later reading, and the same one again, say nothing new.
    let before = kept(&p);
    logins(&ctx, 40, true).await;
    logins(&ctx, 30, true).await;
    // One that has a worker keeps it.
    logins(&ctx, 50, false).await;
    assert_eq!(kept(&p), before);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_newer_observation_does_not_consume_an_interrupted_sign_in() {
    let (p, unit, ctx, m) = setup().await;
    roomy(&p, 1).await;
    revise(&p, "rules", "doc.rules.rules", |rules| {
        rules["mix"][0]["models"]
            .as_array_mut()
            .unwrap()
            .truncate(1);
        rules["mix"][0]["models"][0]["accounts"] = json!(["claude-a"]);
    })
    .await;
    let signed_out = read_login(10, "host-a", "claude-a", false);
    assert_eq!(dispatch().handle(&ctx, &signed_out).await, Handled::Done);
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    let answering = p.answer_requests(&unit).await;

    let signed_in = read_login(20, "host-a", "claude-a", true);
    p.hub.cut("doc.coordinator.pool", 0);
    assert!(matches!(
        dispatch().handle(&ctx, &signed_in).await,
        Handled::Stuck(_)
    ));
    let observed = read_login(30, "host-a", "claude-a", true);
    assert_eq!(dispatch().handle(&ctx, &observed).await, Handled::Done);
    assert!(assigned(&p).is_empty());

    assert_eq!(dispatch().handle(&ctx, &signed_in).await, Handled::Done);
    assert_eq!(assigned(&p), [2385]);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_login_of_another_host_that_is_signed_out_changes_nothing() {
    let (p, unit, ctx, m) = setup().await;
    roomy(&p, 1).await;
    let answering = p.answer_requests(&unit).await;
    for (n, (_, name)) in (10..).zip(LOGINS) {
        let m = read_login(n, "host-z", name, false);
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    }
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_eq!(assigned(&p), [2385]);
    assert!(answering.findings().is_empty());
}

/// Only claude-b on host-a can implement. The deputy ran out on the named
/// host in the same second as this login's reading.
async fn quota_end(host: &str) -> (Player, UnitToml, Ctx, Message) {
    let (p, unit, ctx, m) = setup().await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["dispatch_hold"]["holds"] = json!([]);
        let models = &mut r["mix"][0]["models"];
        models.as_array_mut().unwrap().truncate(1);
        models[0]["accounts"] = json!(["claude-b"]);
    })
    .await;
    let mut e = example("bridge/evt.bridge.turn.v2.examples/ok/ended-deputy.json");
    e["env"]["sender"] = json!(format!("bridge.{host}"));
    e["body"]["host"] = json!(host);
    e["body"]["id"] = json!(format!("20261223T160000Z-{host}-deputy-1-1"));
    e["body"]["outcome"] = json!("quota");
    let end = Message::decode(&serde_json::to_vec(&e).unwrap(), Place::new("EVT", 10)).unwrap();
    p.clock.set(end.env.time);
    collect(&p, &ctx, end.env.time).await;
    assert_eq!(dispatch().handle(&ctx, &end).await, Handled::Done);
    (p, unit, ctx, m)
}

async fn collect(p: &Player, ctx: &Ctx, at: hgl_ai_kit::Time) {
    readings(p, ctx, |r| {
        if r["login"] == "claude-b" {
            r["observed_at"] = json!(utc_stamp(at));
            r["collected_at"] = json!(utc_stamp(at));
        }
    })
    .await;
}

#[tokio::test]
async fn a_quota_end_spends_only_the_login_on_the_host_of_the_turn() {
    for host in ["host-z", "host-a"] {
        let (p, unit, ctx, m) = quota_end(host).await;
        let answering = p.answer_requests(&unit).await;
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        if host == "host-a" {
            assert_eq!(binds(&p), 0);
            assert_eq!(waiting(&ctx).await.len(), 1);
            p.clock.advance(chrono::Duration::seconds(1));
            collect(&p, &ctx, ctx.hub.clock().now()).await;
            hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
            let wake = resets(&p).remove(0);
            assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
        }
        assert_eq!(assigned(&p), [2385], "{host}");
        assert_eq!(binds(&p), 1);
        assert!(waiting(&ctx).await.is_empty());
        assert!(answering.findings().is_empty());
    }
}

#[tokio::test]
async fn a_quota_end_blocks_both_logins_until_a_later_shared_reading() {
    for target in ["claude-b", "other"] {
        shared_quota_end(target, false).await;
    }
}

#[tokio::test]
async fn a_guarded_peer_waits_for_a_reading_after_the_unguarded_writer_ran_out() {
    shared_quota_end("other", true).await;
}

// claude-b ran out on host-a. It writes the reading in the unguarded case.
async fn shared_quota_end(target: &str, unguarded_writer: bool) {
    let (p, unit, ctx, m) = quota_end("host-a").await;
    let answering = p.answer_requests(&unit).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["accounts"]["other"] = r["accounts"]["claude-b"].clone();
        r["accounts"]["other"]["host"] = json!("host-b");
        r["mix"][0]["models"][0]["accounts"] = json!([target]);
        let guard = |login| {
            json!({
                "runtime":"claude","profile":login,"model":"claude-opus-5-5",
                "account":"000000000001","max_age_s":1800,
                "limits":[{"scope":"all","window":"week","stop_at_pct":90}]
            })
        };
        r["usage_dispatch"] = json!({"guards":{"peer":guard("other")}});
        if !unguarded_writer {
            r["usage_dispatch"]["guards"]["b"] = guard("claude-b");
        }
    })
    .await;
    let key = "doc.usage.account.claude.000000000001";
    let ended = ctx.hub.clock().now();
    let second = chrono::Duration::seconds(1);
    for at in [ended - second, ended, ended + second] {
        p.clock.set(at.max(ended));
        revise(&p, "usage", key, |r| {
            if !unguarded_writer {
                r["host"] = json!("host-b");
                r["login"] = json!("other");
            }
            r["observed_at"] = json!(utc_stamp(at));
            r["collected_at"] = json!(utc_stamp(at));
        })
        .await;
        if at < ended {
            assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
            assert_eq!(binds(&p), 0);
            assert_eq!(waiting(&ctx).await.len(), 1);
        } else {
            hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
            assert_eq!(resets(&p).len(), usize::from(at > ended));
        }
    }
    let wake = resets(&p).remove(0);
    assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    assert_eq!(assigned(&p), [2385]);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_reading_one_second_ahead_wakes_the_task_without_another_write() {
    let (p, unit, ctx, m) = quota_end("host-a").await;
    let answering = p.answer_requests(&unit).await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_eq!(waiting(&ctx).await.len(), 1);

    let second = chrono::Duration::seconds(1);
    p.clock.advance(second);
    collect(&p, &ctx, ctx.hub.clock().now() + second).await;
    let (watching, idle) = idling(&ctx, WAITS);
    let wake = reset(&p, &watching, async {
        idle.notified().await;
        assert!(resets(&p).is_empty());
        p.clock.advance(second);
    })
    .await;
    assert_eq!(resets(&p).len(), 1);
    assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    assert_eq!(assigned(&p), [2385]);
    assert!(waiting(&ctx).await.is_empty());
    assert!(answering.findings().is_empty());
}

/// The sign-in is on record before the room is offered.
#[tokio::test]
async fn a_cut_at_the_sign_in_still_offers_the_room() {
    // Before and after the sign-in is kept, at the reservation, after the bind,
    // at the note, and once the task has its worker.
    for (point, after) in [
        (WAITS, 0),
        ("doc.coordinator.pool", 0),
        ("evt.coordinator.decision", 0),
        (IMPL_INBOX, 0),
        (WAITS, 1),
    ] {
        let (p, unit, ctx, m) = setup().await;
        roomy(&p, 1).await;
        let answering = p.answer_requests(&unit).await;
        logins(&ctx, 10, false).await;
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        for (n, (host, name)) in (20..).zip(&LOGINS[..2]) {
            let m = read_login(n, host, name, true);
            assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
        }
        // No family is left for the review.
        assert_eq!(assigned(&p), Vec::<u64>::new());
        let last = read_login(22, LOGINS[2].0, LOGINS[2].1, true);
        let mut d = dispatch();
        if point == IMPL_INBOX {
            // The hub in memory cuts no note.
            d.notes = Arc::new(CutDelivery);
        } else {
            p.hub.cut(point, after);
        }
        let first = d.handle(&ctx, &last).await;
        assert!(
            matches!(first, Handled::Stuck(_)),
            "{point} {after} {first:?}"
        );
        assert_eq!(dispatch().handle(&ctx, &last).await, Handled::Done);
        assert_eq!(assigned(&p), [2385], "{point} {after}");
        assert_eq!(waiting(&ctx).await, Vec::<Value>::new());
        assert!(answering.findings().is_empty());
    }
}

/// The operator can set usage aside, but no turn starts under such a login.
#[tokio::test]
async fn a_step_binds_no_worker_to_a_login_that_is_signed_out() {
    let (p, _, ctx, m) = spent(1, false).await;
    logins(&ctx, 10, false).await;
    let issue = m.body["number"].as_u64().unwrap();
    let ask = super::step::request("ov-1", issue, super::step::assign());
    let why = super::step::refusal(super::step::take(&ctx, &ask).await);
    assert!(why.contains("signed-out"), "{why}");
    assert_eq!(binds(&p), 0);
}

/// #6139: an active task waiting for an account at its limit does not stop a
/// new task on disjoint accounts, while keeping the first claim on the account
/// it waits for.
#[tokio::test]
async fn a_task_waiting_for_an_account_does_not_block_disjoint_starts() {
    let (mut p, unit, ctx, m) = setup().await;
    let now = ctx.hub.clock().now();
    let mut usage =
        example("usage/doc.usage.account.v1.examples/ok/v3-login-under-a-second-user.json");
    usage["runtime"] = json!("agy");
    usage["account"] = json!("0000000000aa");
    usage["host"] = json!("host-c");
    usage["login"] = json!("gemini-a");
    usage["user"] = json!("hgl");
    usage["observed_at"] = json!(utc_stamp(now));
    usage["collected_at"] = json!(utc_stamp(now));
    p.connect("usage")
        .doc_create("doc.usage.account.agy.0000000000aa", usage)
        .await
        .unwrap();
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(3);
        r["dispatch_hold"]["holds"] = json!([]);
        r["models"]["gemini-4-neon"] = json!({"family":"gemini"});
        r["accounts"]["claude-a"]
            .as_object_mut()
            .unwrap()
            .remove("models");
        // Designer control seat holds 1 slot on codex-b; workers = 2 leaves
        // exactly 1 task slot on codex-b.
        r["accounts"]["codex-b"]["workers"] = json!(2);
        r["accounts"]["gemini-a"] = json!({
            "host":"host-c","user":"hgl","runtime":"agy","plan":"pro","workers":2
        });
        r["mix"] = json!([
            {"role":"impl","class":"complex","models":[{"model":"claude-opus-5-5","accounts":["claude-a"]}]},
            {"role":"review-final","class":"complex","models":[{"model":"gpt-6.2-sol","accounts":["codex-b"]}]},
            {"role":"impl","class":"standard","models":[{"model":"claude-opus-5-5","accounts":["claude-b"]}]},
            {"role":"review-final","class":"standard","models":[{"model":"gemini-4-neon","accounts":["gemini-a"]}]}
        ]);
    })
    .await;
    let answering = p.answer_requests(&unit).await;

    // Task 2385 (complex: claude-a + codex-b) starts first.
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    assert_eq!(assigned(&p), [2385]);

    // codex-b hits its limit for 1 hour of virtual time.
    readings(&p, &ctx, |r| {
        if r["login"] == "codex-b" {
            r["exhaustion"] = json!([{"scope":"all","window":"week",
                "observed_at":utc_stamp(now),"resets_at":utc_stamp(now + HOUR)}]);
        }
    })
    .await;

    // Task 77 (standard: claude-b + gemini-a) uses disjoint accounts and starts.
    let mut disjoint = label(&p, &m, 2, ("hgl-ai", 77)).await;
    disjoint.body["names"] = json!(["complexity:standard", "ready", "risk:ordinary", "tooling"]);
    assert_eq!(dispatch().handle(&ctx, &disjoint).await, Handled::Done);
    assert_eq!(assigned(&p), [2385, 77]);

    // Task 66 (complex: needs codex-b too) parks for allowance with its own
    // reason, not task 2385's.
    let overlapping = label(&p, &m, 3, ("hgl-ai", 66)).await;
    assert_eq!(dispatch().handle(&ctx, &overlapping).await, Handled::Done);
    assert_eq!(assigned(&p), [2385, 77]);
    let park_for = |p: &Player, issue: u64| {
        p.hub
            .stored()
            .into_iter()
            .map(|s| s.decode().unwrap())
            .rfind(|m| {
                m.body["action"] == "park"
                    && m.env.about.as_ref().and_then(|a| a.issue) == Some(issue)
            })
            .unwrap()
    };
    let park = park_for(&p, 66);
    assert_eq!(park.body["for"], "allowance");
    let why = park.body["reason"].as_str().unwrap();
    assert!(why.contains("hgl-ai#66 review-final"), "{why}");
    assert!(!why.contains("hgl-ai#2385"), "{why}");

    // Virtual time passes the reset: codex-b is usable again, but task 2385
    // keeps the first claim on codex-b's single task slot so task 66 stays
    // held for task 2385 rather than starving it.
    let wake = reset(&p, &ctx, async {
        p.clock.advance(HOUR);
    })
    .await;
    assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    assert_eq!(assigned(&p), [2385, 77]);
    let held = park_for(&p, 66);
    assert_eq!(held.body["for"], "room");
    let why = held.body["reason"].as_str().unwrap();
    assert!(
        why.contains("hgl-ai#66 review-final") && why.contains("held for hgl-ai#2385 review-final"),
        "{why}"
    );

    // Once task 2385 ends, codex-b is free and task 66 starts.
    let done = end(&m, 50, true);
    assert_eq!(dispatch().handle(&ctx, &done).await, Handled::Done);
    assert_eq!(assigned(&p), [2385, 77, 66]);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_login_change_in_a_replacement_evt_can_have_a_lower_place() {
    for signed_in in [false, true] {
        let (p, _, ctx, _) = setup().await;
        let read = |seq, state| read_login(seq, "host-a", "claude-a", state);
        for seq in [90, 91] {
            assert_eq!(
                dispatch().handle(&ctx, &read(seq, !signed_in)).await,
                Handled::Done
            );
        }
        p.clock.advance(chrono::Duration::seconds(1));
        p.hub.remake_stream("EVT");
        assert_eq!(
            dispatch().handle(&ctx, &read(3, signed_in)).await,
            Handled::Done
        );
        let doc = ctx.hub.doc_get(WAITS).await.unwrap().unwrap();
        let login = doc.value["logins"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["host"] == "host-a" && v["login"] == "claude-a")
            .unwrap();
        assert_eq!(login["signed_in"], signed_in);
        assert_eq!(login["at"], 3);
    }
}

#[tokio::test]
async fn a_legacy_login_is_dated_by_its_document_before_evt_replacement() {
    let (p, _, ctx, _) = setup().await;
    ctx.hub
        .doc_create(
            WAITS,
            json!({"waits":[],"logins":[{
                "host":"host-a","login":"claude-a","at":5,"observed":9,"signed_in":false
            }]}),
        )
        .await
        .unwrap();
    p.clock.advance(chrono::Duration::seconds(1));
    p.hub.remake_stream("EVT");
    // The replacement already extends beyond both saved places.
    super::review::routing::upgrade(&p, 10);
    let m = read_login(3, "host-a", "claude-a", true);
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    let doc = ctx.hub.doc_get(WAITS).await.unwrap().unwrap();
    assert_eq!(doc.value["logins"][0]["signed_in"], true);
}

#[tokio::test]
async fn a_rewritten_legacy_list_can_still_hold_places_beyond_the_new_evt() {
    rewritten_list(false).await;
}

#[tokio::test]
async fn dispatch_keeps_the_old_places_seen_by_a_watcher_still_writing() {
    rewritten_list(true).await;
}

async fn rewritten_list(overlap: bool) {
    let (p, _, ctx, _) = setup().await;
    ctx.hub
        .doc_create(
            WAITS,
            json!({"waits":[],"logins":[
                {"host":"host-a","login":"claude-a","at":90,"signed_in":false},
                {"host":"host-a","login":"claude-b","at":2,"observed":91,"signed_in":false}
            ]}),
        )
        .await
        .unwrap();
    p.clock.advance(chrono::Duration::seconds(1));
    p.hub.remake_stream("EVT");
    super::review::routing::upgrade(&p, 5);
    // An earlier version changed a different login in the shared record.
    revise(&p, "coordinator", WAITS, |doc| {
        doc["logins"].as_array_mut().unwrap().push(json!({
            "host":"host-b","login":"codex-b","at":5,"signed_in":false
        }));
    })
    .await;
    // The watcher sees the old places beyond the tail. By the time the
    // queued sign-ins reach dispatch, unrelated traffic has hidden that fact.
    let (watching, idle) = idling(&ctx, WAITS);
    let watch = hgl_ai_coordinator::watch(watching.hub, Live::default(), Default::default());
    tokio::pin!(watch);
    let mut readings = [3, 4, 2].into_iter().zip(LOGINS);
    if overlap {
        let gate = p.hub.gate(&format!("put:{WAITS}"));
        tokio::select! {
            never = &mut watch => match never {},
            () = gate.reached() => (),
        }
        super::review::routing::upgrade(&p, 100);
        let (seq, (host, login)) = readings.next().unwrap();
        let m = read_login(seq, host, login, true);
        let d = dispatch();
        let read = p.hub.gate(&format!("get:{WAITS}"));
        let handling = d.handle(&ctx, &m);
        tokio::pin!(handling);
        tokio::select! {
            result = &mut handling => panic!("dispatch skipped the login list: {result:?}"),
            () = read.reached() => read.open(),
        }
        // Give dispatch the first chance to migrate the same revision.
        tokio::select! {
            biased;
            result = handling => assert_eq!(result, Handled::Done),
            never = async { gate.open(); watch.await } => match never {},
        }
    } else {
        tokio::select! {
            never = watch => match never {},
            () = idle.notified() => (),
        }
        super::review::routing::upgrade(&p, 100);
    }
    for (seq, (host, login)) in readings {
        let m = read_login(seq, host, login, true);
        assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    }
    let doc = ctx.hub.doc_get(WAITS).await.unwrap().unwrap();
    for login in doc.value["logins"].as_array().unwrap() {
        assert_eq!(login["signed_in"], login["login"] != "codex-b", "{login}");
    }
}
