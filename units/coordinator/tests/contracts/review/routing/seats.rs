//! What a bridge says again of a seat (#4679).
use super::*;

const SEAT: &str = "doc.bridge.seat.worker.review-final.demo.12";
const SEEN: &str = "doc.coordinator.seat.worker.review-final.demo.12";
const POOL: &str = "doc_get doc.coordinator.pool";

/// What the reviewer's bridge says of it at each beat.
fn now(seq: u64, state: &str) -> Message {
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

async fn routes(ctx: &Ctx, m: &Message) -> bool {
    cost(ctx, m).await.iter().any(|call| call == POOL)
}

#[tokio::test]
async fn a_statement_that_a_bridge_repeats_costs_two_reads() {
    let (p, unit, ctx, m) = setup_route(14, false, false).await;
    let answering = p.answer_requests(&unit).await;
    play(&ctx, &m).await;
    bound_astra(&p).await;
    let first = cost(&ctx, &now(40, "idle")).await;
    assert!(first.iter().any(|call| call == POOL), "{first:?}");
    let writes = p.hub.writes().len();
    let mut again = now(41, "idle");
    // Its turns' times say nothing of the task.
    again.body["activity"]["last_turn_ended_at"] = json!("20261219T085000Z");
    for m in [&again, &again, &now(42, "idle")] {
        let mut calls = cost(&ctx, m).await;
        calls.sort();
        let binds = "doc_get doc.coordinator.binds";
        assert_eq!(calls, [binds, &format!("doc_get {SEEN}")], "{first:?}");
    }
    assert_eq!(p.hub.writes().len(), writes);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn what_a_seat_that_is_no_reviewer_does_now_costs_nothing() {
    let (_p, _, ctx, _) = setup_route(14, false, false).await;
    for name in ["idle", "busy", "held", "idle-deputy", "pin-idle"] {
        let m = event(&format!("bridge/evt.bridge.seat.v1.examples/ok/{name}"), 40);
        assert_eq!(cost(&ctx, &m).await, Vec::<String>::new(), "{name}");
    }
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

/// The task waits for the seat's document. The next beat after that can be read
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
    play(&ctx, &now(43, "idle")).await;
    assert!(unjudged().await);
    revise(&p, "bridge.host-b", SEAT, |d| d["voided"] = json!([])).await;
    play(&ctx, &now(44, "idle")).await;
    assert!(!unjudged().await);
    assert!(answering.findings().is_empty());
}

/// A listing does not wait for one document before it asks for the next.
#[tokio::test]
async fn a_listing_reads_its_documents_side_by_side() {
    let (p, unit, ctx, m) = setup_route(14, false, false).await;
    let answering = p.answer_requests(&unit).await;
    let bridge = p.connect("bridge.host-a");
    for issue in 100..140 {
        let seat = json!({"kind":"worker","role":"impl","repo":"demo","issue":issue});
        let doc = json!({"seat":seat,"repo":"demo","issue":issue,"bindings":[]});
        let key = format!("doc.bridge.seat.worker.impl.demo.{issue}");
        bridge.doc_create(&key, doc).await.unwrap();
    }
    let altered = Altered::new(&ctx);
    let gets = altered.gets.clone();
    let mut side = ctx.clone();
    side.hub = Arc::new(altered);
    play(&side, &m).await;
    assert!(gets.lock().unwrap().1 >= 40, "{:?}", gets.lock().unwrap());
    assert!(answering.findings().is_empty());
}
