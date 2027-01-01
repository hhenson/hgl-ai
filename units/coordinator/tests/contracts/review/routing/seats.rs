//! What a bridge says again of a seat (#4679).
use super::*;

const SEAT: &str = "doc.bridge.seat.worker.review-final.demo.12";
const SEEN: &str = "doc.coordinator.seat.worker.review-final.demo.12";
const POOL: &str = "doc_get doc.coordinator.pool";
/// Which EVT is today's.
const EVT: &str = "stream_state evt.forge.pr";

/// What the reviewer's bridge says of it at each beat.
pub(super) fn now(seq: u64, state: &str) -> Message {
    let mut m = effort(seq, "high");
    m.env.id = format!("now-{seq}");
    m.body["state"] = json!(state);
    m.body["binding"] = json!({"host":"host-b","number":1});
    m.body["activity"] = json!({"observed_since":"20261219T082500Z"});
    if state == "held" {
        m.body["held"] = json!({"id":1,"rules":7,"reason":"a hold","queued":0});
    }
    m
}

/// The operations that the hub is asked for to handle this event.
async fn cost(ctx: &Ctx, m: &Message) -> Vec<String> {
    let (ctx, calls) = counted(ctx);
    play(&ctx, m).await;
    let mut calls = calls.lock().unwrap();
    std::mem::take(&mut *calls)
}

/// The same statement, made so many seconds after the first of a test.
fn at(mut m: Message, seconds: i64) -> Message {
    m.env.time += chrono::Duration::seconds(seconds);
    m
}

async fn routes(ctx: &Ctx, m: &Message) -> bool {
    cost(ctx, m).await.iter().any(|call| call == POOL)
}

#[tokio::test]
async fn a_statement_that_a_bridge_repeats_costs_two_reads() {
    let (p, unit, ctx, m) = setup_route(14, false, false).await;
    let answering = p.answer_requests(&unit).await;
    // One service, which reads the rules at its first event alone.
    let d = service();
    let cost = async |ctx: &Ctx, m: &Message| {
        let (ctx, calls) = counted(ctx);
        assert_eq!(d.handle(&ctx, m).await, Handled::Done);
        std::mem::take(&mut *calls.lock().unwrap())
    };
    cost(&ctx, &m).await;
    bound_astra(&p).await;
    let first = cost(&ctx, &now(40, "idle")).await;
    assert!(first.iter().any(|call| call == POOL), "{first:?}");
    let writes = p.hub.writes().len();
    let mut again = now(41, "idle");
    // Its turns' times say nothing of the task.
    again.body["activity"]["last_turn_ended_at"] = json!("20261219T085000Z");
    for m in [&again, &again, &now(42, "idle")] {
        let reads = [EVT.to_owned(), format!("doc_get {SEEN}")];
        assert_eq!(cost(&ctx, m).await, reads);
    }
    assert_eq!(p.hub.writes().len(), writes);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn seat_repeats_use_the_new_limit_after_the_rules_event() {
    let (p, unit, ctx, m) = setup_route(14, false, false).await;
    let answering = p.answer_requests(&unit).await;
    let d = service();
    let route = async |m: &Message| {
        let (counting, calls) = counted(&ctx);
        assert_eq!(d.handle(&counting, m).await, Handled::Done);
        calls.lock().unwrap().iter().any(|call| call == POOL)
    };
    assert!(route(&m).await);
    bound_astra(&p).await;
    assert!(route(&now(40, "idle")).await);
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["coordinator"] = json!({"seat_repeat_s": 0});
    })
    .await;
    assert!(!route(&now(41, "idle")).await);
    route(&changed(42)).await;
    assert!(route(&now(43, "idle")).await);
    assert!(answering.findings().is_empty());
}

/// The start of a service without a readiness socket reads no rules.
#[tokio::test]
async fn the_first_repeat_after_a_restart_uses_the_live_limit() {
    let (p, unit, ctx, m) = setup_route(14, false, false).await;
    let answering = p.answer_requests(&unit).await;
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["coordinator"] = json!({"seat_repeat_s": 0});
    })
    .await;
    play(&ctx, &m).await;
    bound_astra(&p).await;
    assert!(routes(&ctx, &now(40, "idle")).await);
    // Each `play` is a new service.
    assert!(routes(&ctx, &at(now(41, "idle"), 10)).await);
    assert!(answering.findings().is_empty());
}

/// Invalid rules can hold a shorter limit, so they are no reason to skip a repeat.
#[tokio::test]
async fn invalid_rules_at_a_restart_let_no_repeat_be_skipped() {
    let (p, unit, ctx, m) = setup_route(14, false, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    bound_astra(&p).await;
    assert!(routes(&ctx, &now(40, "idle")).await);
    let set = async |coordinator: Value| {
        revise(&p, "rules", "doc.rules.rules", |r| {
            r["coordinator"] = coordinator;
        })
        .await;
    };
    set(json!({"seat_repeat_s": 0, "history_reads": 0})).await;
    let d = service();
    let route = async |m: &Message| {
        let (counting, calls) = counted(&ctx);
        assert_eq!(d.handle(&counting, m).await, Handled::Done);
        calls.lock().unwrap().iter().any(|call| call == POOL)
    };
    for seq in [41, 42] {
        assert!(route(&at(now(seq, "idle"), 10)).await, "{seq}");
    }
    // Usable ones are in force from the next statement on.
    set(json!({"seat_repeat_s": 60})).await;
    assert!(!route(&at(now(43, "idle"), 20)).await);
    assert!(answering.findings().is_empty());
}

/// The bridge said at 60 of an EVT that has gone since that it released the binding.
/// Its document does not have that.
#[tokio::test]
async fn what_a_seat_says_after_evt_is_remade_counts_from_any_place() {
    use super::landing::restored::{remake, unmark};
    for (place, marked) in [(20, true), (20, false), (60, true), (60, false)] {
        let (p, unit, ctx, m) = setup_route(14, false, false).await;
        let answering = p.answer_requests(&unit).await;
        play(&ctx, &m).await;
        play(&ctx, &receipt(&asks(&p)[0], 41, SOL, "clean")).await;
        bound_astra(&p).await;
        let mut released = effort(60, "high");
        released.env.id = "released".into();
        released.body["state"] = json!("released");
        play(&ctx, &released).await;
        // In one EVT the place tells which is the newer.
        play(&ctx, &effort(59, "high")).await;
        assert_eq!(asks(&p).len(), 1, "{place} {marked}");
        if !marked {
            unmark(&ctx).await;
        }
        remake(&p);
        let mut now = effort(place, "high");
        now.env.id = "bound-again".into();
        if place == 60 {
            // EVT holds it before the row is read again.
            upgrade(&p, 58);
            inject(&p, &mut now);
            assert_eq!(now.place.seq, 60);
        }
        for _ in 0..2 {
            play(&ctx, &now).await;
            assert_eq!(asks(&p).len(), 2, "{place} {marked}");
        }
        assert!(answering.findings().is_empty());
    }
}

/// The statement at 60 does not fit the binding. An earlier version saved it, and
/// EVT is still the same.
#[tokio::test]
async fn a_late_statement_counts_for_nothing_after_an_older_row_is_dated() {
    use super::landing::restored::unmark;
    let (p, unit, ctx, m) = setup_route(14, false, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    play(&ctx, &receipt(&asks(&p)[0], 41, SOL, "clean")).await;
    bound_astra(&p).await;
    upgrade(&p, 58);
    let mut other = effort(0, "high");
    other.env.id = "of-another-account".into();
    other.body["account"] = json!("codex-a");
    inject(&p, &mut other);
    assert_eq!(other.place.seq, 60);
    play(&ctx, &other).await;
    unmark(&ctx).await;
    play(&ctx, &effort(59, "high")).await;
    assert_eq!(asks(&p).len(), 1);
    play(&ctx, &effort(90, "high")).await;
    assert_eq!(asks(&p).len(), 2);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn what_a_seat_that_is_no_reviewer_does_now_costs_one_read() {
    let (p, _, ctx, _) = setup_route(14, false, false).await;
    let d = service();
    let writes = p.hub.writes().len();
    for name in ["idle", "busy", "held", "idle-deputy", "pin-idle"] {
        let m = event(&format!("bridge/evt.bridge.seat.v1.examples/ok/{name}"), 40);
        // The first one of a task looks at its row too, if there is one.
        assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
        let (counting, calls) = counted(&ctx);
        assert_eq!(d.handle(&counting, &m).await, Handled::Done);
        // A control seat is of no task.
        let reads = usize::from(name != "idle-deputy");
        assert_eq!(*calls.lock().unwrap(), vec![EVT; reads], "{name}");
    }
    assert_eq!(p.hub.writes().len(), writes);
    // One that is not valid is refused all the same.
    let mut bad = event("bridge/evt.bridge.seat.v1.examples/ok/idle", 41);
    bad.body["host"] = json!("host-z");
    let done = service().handle(&ctx, &bad).await;
    assert!(matches!(done, Handled::Refused(_)), "{done:?}");
}

#[tokio::test]
async fn what_is_new_of_a_reviewer_is_taken_up() {
    let (p, unit, ctx, m) = setup_route(14, false, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    bound_astra(&p).await;
    let mut bind = now(46, "idle");
    bind.body["binding"]["number"] = json!(2);
    let mut account = now(48, "idle");
    account.body["account"] = json!("codex-c");
    for (m, new) in [
        (now(40, "idle"), true),
        (now(41, "limited"), true),
        (now(42, "limited"), false),
        (now(43, "held"), true),
        (now(44, "idle"), true),
        (now(45, "idle"), false),
        (bind.clone(), true),
        (bind, false),
        (account, true),
        // One that comes late is taken up, and says nothing of now.
        (now(47, "busy"), true),
        (now(47, "busy"), true),
    ] {
        assert_eq!(routes(&ctx, &m).await, new, "{} {}", m.place.seq, m.body);
    }
    // A binding is stated once, so each copy of that is taken up.
    for _ in 0..2 {
        assert!(routes(&ctx, &effort(49, "high")).await);
    }
    // The end of the worker ends the record.
    assert!(ctx.hub.doc_get(SEEN).await.unwrap().is_some());
    let mut cleared = effort(50, "high");
    cleared.body["state"] = json!("cleared");
    cleared.body["pending"] = json!([]);
    for _ in 0..2 {
        assert!(routes(&ctx, &cleared).await);
        assert!(ctx.hub.doc_get(SEEN).await.unwrap().is_none());
    }
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_statement_that_was_cut_is_taken_up_when_it_comes_again() {
    let (p, unit, ctx, m) = setup_route(14, false, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    bound_astra(&p).await;
    let rules = ctx.hub.doc_get("doc.rules.rules").await.unwrap().unwrap();
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["models"] = json!("cut")
    })
    .await;
    let idle = now(40, "idle");
    let done = service().handle(&ctx, &idle).await;
    assert!(matches!(done, Handled::Stuck(_)), "{done:?}");
    revise(&p, "rules", "doc.rules.rules", |r| *r = rules.value).await;
    assert!(routes(&ctx, &idle).await);
    assert!(!routes(&ctx, &idle).await);
    assert!(answering.findings().is_empty());
}

/// The beats of twenty minutes are read late, in one go.
#[tokio::test]
async fn a_backlog_of_repeats_routes_once_for_each_wait() {
    let (p, unit, ctx, m) = setup_route(14, false, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    bound_astra(&p).await;
    let mut routed = Vec::new();
    for beat in 0..40 {
        let seconds = 30 * beat;
        if routes(&ctx, &at(now(40 + beat as u64, "idle"), seconds)).await {
            routed.push(seconds);
        }
    }
    assert_eq!(routed, [0, 300, 600, 900]);
    // A bridge whose clock was ahead is not passed over until that time.
    assert!(routes(&ctx, &at(now(90, "idle"), 60)).await);
    assert!(!routes(&ctx, &at(now(91, "idle"), 90)).await);
    assert!(answering.findings().is_empty());
}

/// The bridge has yet to read the rules that offer the final reviewer, so it
/// refuses the bind. No event says when it has.
#[tokio::test]
async fn a_repeat_asks_again_for_a_review_that_a_bridge_refused() {
    let (p, unit, ctx, m) = setup_route(19, true, false).await;
    let mut offers = Value::Null;
    revise(&p, "rules", "doc.rules.rules", |r| {
        offers = std::mem::replace(&mut r["mix"][1]["models"], json!([]));
    })
    .await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    let first = all(&p, "req.bridge.bind")[0].clone();
    bridge_wrote(&p, &first).await;
    play(&ctx, &receipt(&asks(&p)[0], 41, NEON, "clean")).await;
    let idle = |seq, seconds| {
        let mut m = at(now(seq, "idle"), seconds);
        for (key, value) in [
            ("seat", &first.body["worker"]),
            ("model", &first.body["model"]),
        ] {
            m.body[key] = value.clone();
        }
        m
    };
    play(&ctx, &idle(42, 0)).await;
    assert!(answering.findings().is_empty());
    drop(answering);
    revise(&p, "rules", "doc.rules.rules", |r| {
        r["mix"][1]["models"] = offers
    })
    .await;
    let binds = all(&p, "req.bridge.bind").len();
    let changed = changed(43);
    tokio::join!(play(&ctx, &changed), async {
        p.hub
            .until(|_| all(&p, "req.bridge.bind").len() > binds)
            .await;
        let req = all(&p, "req.bridge.bind").pop().unwrap();
        let reply = Reply::refused("the mix gives review-final no such model");
        let bridge = p.connect("bridge.host-b");
        bridge.answer(&req, reply.body(&req.env.id)).await.unwrap();
    });
    let answering = p.answer_requests(&unit).await;
    assert_eq!(asks(&p).len(), 1);
    play(&ctx, &idle(44, 30)).await;
    assert_eq!(asks(&p).len(), 1);
    play(&ctx, &idle(45, 300)).await;
    assert_eq!(asks(&p).len(), 2);
    assert!(answering.findings().is_empty());
}

/// At the end of the task the reviewer's document named another issue, so it
/// got no note. It is put right with the same binding, and no event says so.
#[tokio::test]
async fn a_repeat_brings_the_closing_note_to_a_seat_that_was_put_right() {
    let (p, unit, ctx, m) = setup_route(14, false, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    bound_astra(&p).await;
    play(&ctx, &now(40, "idle")).await;
    revise(&p, "bridge.host-b", SEAT, |d| d["issue"] = json!(13)).await;
    let mut landed = event("lander/evt.lander.landed.v1.examples/ok/by-rules", 41);
    let about = landed.env.about.as_mut().unwrap();
    about.repo = Some("demo".into());
    (about.issue, about.pr) = (Some(12), Some(40));
    about.head = Some(HEAD.into());
    play(&ctx, &landed).await;
    let told = || {
        let mut notes = all(&p, "note.landed");
        notes.retain(|m| m.env.recipient().unwrap().key().unwrap() == SEAT[16..]);
        notes.len()
    };
    assert_eq!(told(), 0);
    revise(&p, "bridge.host-b", SEAT, |d| d["issue"] = json!(12)).await;
    play(&ctx, &at(now(42, "idle"), 30)).await;
    assert_eq!(told(), 0);
    for (seq, seconds) in [(43, 300), (44, 600)] {
        play(&ctx, &at(now(seq, "idle"), seconds)).await;
        assert_eq!(told(), 1);
    }
    assert!(answering.findings().is_empty());
}

/// The task waits for the seat's document. A repeat after that can be read
/// takes the task up, though the bridge says what it said before.
#[tokio::test]
async fn a_repeated_statement_wakes_a_task_that_waits_for_the_seat() {
    let (p, unit, ctx, m) = setup_route(14, false, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    play(&ctx, &now(40, "idle")).await;
    assert!(!routes(&ctx, &now(41, "idle")).await);
    bound_astra(&p).await;
    revise(&p, "bridge.host-b", SEAT, |d| d["voided"] = json!("none")).await;
    let mut bound = effort(42, "high");
    inject(&p, &mut bound);
    play(&ctx, &bound).await;
    let unjudged = async || {
        let pool = ctx.hub.doc_get("doc.coordinator.pool").await.unwrap();
        pool.unwrap().value["row"].get("unjudged").is_some()
    };
    assert!(unjudged().await);
    play(&ctx, &at(now(43, "idle"), 300)).await;
    assert!(unjudged().await);
    revise(&p, "bridge.host-b", SEAT, |d| d["voided"] = json!([])).await;
    play(&ctx, &at(now(44, "idle"), 600)).await;
    assert!(!unjudged().await);
    assert!(answering.findings().is_empty());
}

/// Migrating a legacy pool reads its archives concurrently, where the hub has no batch reads.
#[tokio::test]
async fn the_rows_are_read_side_by_side() {
    // As many as the host file allows, or the default of 64.
    for (tuning, allowed) in [("document_reads = 3", 3..=3), ("", 40..=64)] {
        let file = HostFile::new(&format!("document-reads-{}", allowed.end()));
        file.set(tuning);
        let (p, unit, ctx, m) = setup_route(14, false, false).await;
        let answering = p.answer_requests(&unit).await;
        let own = p.connect("coordinator");
        revise(&p, "coordinator", "doc.coordinator.pool", |pool| {
            pool.as_object_mut().unwrap().remove("open_archives");
        })
        .await;
        for issue in 100..140 {
            let row = json!({"task":{"repo":"demo","issue":issue},
                "work":{"class":null,"writers":[],"asks":{},"ended":true},
                "label_id":null,"pending":null,"deferred":null});
            let doc = json!({"revision":1,"row":row});
            let key = format!("doc.coordinator.task.demo.{issue}");
            own.doc_create(&key, doc).await.unwrap();
        }
        let altered = Altered::new(&ctx);
        let gets = altered.gets.clone();
        let mut side = ctx.clone();
        side.hub = Arc::new(altered);
        let d = file.start(service());
        assert_eq!(d.handle(&side, &m).await, Handled::Done);
        let most = gets.lock().unwrap().1;
        assert!(allowed.contains(&most), "{most}");
        assert!(answering.findings().is_empty());
    }
}
