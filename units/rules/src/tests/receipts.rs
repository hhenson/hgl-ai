//! Crash before the answer, then replay the same request across a downgrade.
use super::*;
use sha2::{Digest, Sha256};

const JOURNAL: &str = "doc.rules.journal";

fn fingerprint(m: &Message) -> String {
    assert!(m.env.seat_parts.is_none());
    let identity = json!([m.env.sender, m.env.seat, m.env.role, m.body]);
    format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&identity).unwrap())
    )
}

// f3a08bb2 settles an outcome verbatim, then checks only fingerprint
// before indexing result. A missing result becomes a successful JSON null.
async fn old_replay(ctx: &Ctx, m: &Message) -> Reply {
    let h = ctx.hub.as_ref();
    let journal = h.doc_get(JOURNAL).await.unwrap().unwrap().value;
    let saved = match h.doc_get(&store::receipt(&m.env.id)).await.unwrap() {
        Some(d) => d.value,
        None => {
            assert_eq!(journal["outcome"]["id"], m.env.id);
            journal["outcome"]["receipt"].clone()
        }
    };
    if saved["fingerprint"] != fingerprint(m) {
        return Reply::refused("request id already used");
    }
    Reply::value(saved["result"].clone()).repeated()
}

async fn crash_after(point: &str, skip: usize) {
    let (bus, ctx) = fixture();
    let h = ctx.hub.as_ref();
    // A legacy pin can have a long reason. The current document fits,
    // but a journal plan containing the new pin would exceed the limit.
    let pin = fleet()["pins"]["bridge"].clone();
    let mut doc = json!({"pins":{"other":pin}});
    doc["pins"]["other"]["reason"] = json!("x".repeat(hub::nats::MAX_MESSAGE_BYTES - 512));
    assert!(serde_json::to_vec(&doc).unwrap().len() < hub::nats::MAX_MESSAGE_BYTES);
    let base = h.doc_create(RULES, doc).await.unwrap();
    let m = message(
        "deploy",
        "pin",
        json!({
            "key":"pins.bridge","value":pin,"by":"deploy","reason":"rollback","if_revision":base
        }),
    );
    let cut = fault::FailOnce::new(ctx.hub.clone());
    cut.arm(point, skip, true);
    let writer = Ctx {
        unit: "rules".into(),
        hub: cut.clone(),
    };
    assert!(Rules.request(&writer, &m).now_or_never().is_none());
    assert!(cut.fired());
    let journal = h.doc_get(JOURNAL).await.unwrap().unwrap().value;
    assert_eq!(journal.get("outcome").is_some(), skip == 0);
    let saved = h.doc_get(&store::receipt("pin")).await.unwrap();
    assert_eq!(saved.is_some(), point != JOURNAL || skip == 1);
    assert_eq!(old_replay(&ctx, &m).await.state, State::Refused);

    let restarted = context(&bus);
    store::apply(restarted.hub.as_ref(), store::Input::Initialize)
        .await
        .unwrap();
    let refusal = Reply::refused("rules document too large").repeated();
    assert_eq!(Rules.request(&restarted, &m).await, refusal);
    assert_eq!(old_replay(&restarted, &m).await.state, State::Refused);
    let mut other = m.clone();
    other.body["reason"] = json!("different");
    assert_eq!(
        Rules.request(&restarted, &other).await,
        Reply::refused("request id already used")
    );
    let current = h.doc_get(RULES).await.unwrap().unwrap();
    assert_eq!(current.revision, base);
    assert!(current.value["pins"].get("bridge").is_none());
    assert!(bus.stored().is_empty());
}

#[tokio::test]
async fn downgrade_with_pending_outcome() {
    crash_after(JOURNAL, 0).await;
}

#[tokio::test]
async fn downgrade_after_receipt_before_release() {
    crash_after(&store::receipt("pin"), 0).await;
}

#[tokio::test]
async fn downgrade_after_release_before_reply() {
    crash_after(JOURNAL, 1).await;
}

#[tokio::test]
async fn earlier_refusals_keep_their_reason_and_value() {
    for pending in [false, true] {
        let (bus, ctx) = fixture();
        let h = ctx.hub.as_ref();
        let base = h.doc_create(RULES, json!({})).await.unwrap();
        let m = message(
            "owner",
            "edit",
            json!({
                "revert":1,"by":"owner","reason":"restore"
            }),
        );
        let mut refusal = Reply::refused("runbook needs a tap by the owner");
        refusal.value = Some(json!({"needs":"tap"}));
        let receipt = json!({"fingerprint":fingerprint(&m),"refusal":refusal});
        let journal = if pending {
            json!({"outcome":{"base":base,"id":"edit","receipt":receipt}})
        } else {
            h.doc_create(&store::receipt("edit"), receipt)
                .await
                .unwrap();
            json!({"current":base})
        };
        h.doc_create(JOURNAL, journal).await.unwrap();
        assert_eq!(Rules.request(&ctx, &m).await, refusal.repeated());
        assert_eq!(h.doc_get(RULES).await.unwrap().unwrap().revision, base);
        assert!(bus.stored().is_empty());
    }
}

#[tokio::test]
async fn genuine_results_still_replay_on_both_readers() {
    let (bus, ctx) = fixture();
    for (id, state) in [
        ("first", "changed"),
        ("again", "unchanged"),
        ("late", "stale"),
    ] {
        let mut m = set(id, "tasks_in_hand", json!(4));
        if state == "stale" {
            m.body["if_revision"] = json!(0);
            m.body["value"] = json!(5);
        }
        let result = ok(&ctx, &m).await;
        assert_eq!(result["state"], state);
        let expected = Reply::value(result).repeated();
        assert_eq!(old_replay(&ctx, &m).await, expected);
        assert_eq!(Rules.request(&ctx, &m).await, expected);
    }
    assert_eq!(bus.stored().len(), 1);
}

async fn interrupted_publication(
    lands: bool,
) -> (MemoryHub, ScriptedClock, Arc<fault::FailOnce>, Message) {
    let (bus, clock) = MemoryHub::scripted();
    let cut = fault::FailOnce::new(context(&bus).hub);
    let edit = set("change", "tasks_in_hand", json!(2));
    cut.arm("evt.rules.changed", 0, lands);
    assert!(
        store::apply(cut.as_ref(), store::Input::Request(&edit))
            .await
            .is_err()
    );
    assert!(cut.fired());
    assert_eq!(bus.stored().len(), usize::from(lands));
    (bus, clock, cut, edit)
}

#[tokio::test]
async fn startup_finishes_a_pending_change_after_a_burst_of_unrelated_events() {
    let (bus, clock, _, edit) = interrupted_publication(false).await;
    let ctx = context(&bus);
    let mut startup = Box::pin(start(ctx.hub.clone()));
    let other = bus.connect("lander");
    for n in 0..ATTEMPTS {
        let gate = bus.gate("publish:evt.rules.changed");
        tokio::select! {
            () = gate.reached() => {}
            _ = &mut startup => panic!("startup ended before conflict {n}"),
        }
        other
            .publish(Draft::new("evt.lander.landed", json!({})).id(format!("other-{n}")))
            .await
            .unwrap();
        gate.open();
    }
    // Deliver the last conflict and let startup begin its backoff.
    assert!((&mut startup).now_or_never().is_none());
    assert_eq!(bus.stored().len(), ATTEMPTS);
    clock.advance(chrono::Duration::seconds(1));
    let service = startup.await.unwrap();
    assert!(Rules.request(&ctx, &edit).await.repeated);
    // Finish the pending change exactly once before announcing startup.
    let after_burst: Vec<_> = bus
        .stored()
        .into_iter()
        .skip(ATTEMPTS)
        .map(|event| event.subject)
        .collect();
    assert_eq!(after_burst, ["evt.rules.changed", "evt.rules.up"]);
    service.stop().await.unwrap();
}

#[tokio::test]
async fn recent_publication_retries_without_a_history_lookup() {
    for landed in [true, false] {
        let (bus, _, cut, edit) = interrupted_publication(landed).await;
        cut.arm("fetch:rules-rev-", 0, false);
        let reply = store::apply(cut.as_ref(), store::Input::Request(&edit))
            .await
            .unwrap();
        assert!(reply.repeated);
        assert!(!cut.fired());
        assert_eq!(bus.stored().len(), 1);
    }
}

fn duplicate_window() -> chrono::Duration {
    chrono::Duration::from_std(hgl_ai_kit::testing::layout::DUPLICATE_WINDOW).unwrap()
}

#[tokio::test]
async fn a_retry_held_past_the_duplicate_window_cannot_append_again() {
    let (bus, clock, cut, edit) = interrupted_publication(true).await;
    let second = chrono::Duration::seconds(1);
    clock.advance(duplicate_window() - second);
    let gate = bus.gate("publish:evt.rules.changed");
    let (reply, ()) = tokio::join!(
        store::apply(cut.as_ref(), store::Input::Request(&edit)),
        async {
            gate.reached().await;
            clock.advance(second + second);
            gate.open();
        }
    );
    assert!(reply.unwrap().repeated);
    assert_eq!(bus.stored().len(), 1);
}

#[tokio::test]
async fn another_event_can_take_the_reserved_place_before_recovery() {
    let (bus, _, cut, edit) = interrupted_publication(false).await;
    cut.publish(Draft::new("evt.rules.changed", json!({})).id("other"))
        .await
        .unwrap();
    cut.arm("fetch:rules-rev-", 0, false);
    let reply = store::apply(cut.as_ref(), store::Input::Request(&edit))
        .await
        .unwrap();
    assert!(reply.repeated);
    assert!(!cut.fired());
    assert_eq!(bus.stored().len(), 2);
}

#[tokio::test]
async fn recovery_checks_history_at_the_window_boundary_or_on_clock_reversal() {
    let (bus, clock, cut, _) = interrupted_publication(true).await;
    let window = duplicate_window();
    let written = clock.now();
    for age in [-window, window] {
        clock.set(written + age);
        cut.arm("fetch:rules-rev-", 0, false);
        assert!(
            store::apply(cut.as_ref(), store::Input::Initialize)
                .await
                .is_err()
        );
        assert!(cut.fired());
    }
    store::apply(cut.as_ref(), store::Input::Initialize)
        .await
        .unwrap();
    assert_eq!(bus.stored().len(), 1);
}

#[tokio::test]
async fn a_legacy_journal_requires_lookup_before_reserving_a_place() {
    for landed in [true, false] {
        let (bus, _, cut, edit) = interrupted_publication(landed).await;
        let mut journal = cut.doc_get(JOURNAL).await.unwrap().unwrap();
        journal
            .value
            .as_object_mut()
            .unwrap()
            .remove("tail")
            .unwrap();
        cut.doc_update(JOURNAL, journal.value, journal.revision)
            .await
            .unwrap();
        cut.arm("fetch:rules-rev-", 0, false);
        let retry = || store::apply(cut.as_ref(), store::Input::Request(&edit));
        assert!(retry().await.is_err());
        assert!(cut.fired());
        assert!(retry().await.unwrap().repeated);
        assert_eq!(bus.stored().len(), 1);
    }
}

#[tokio::test]
async fn a_single_attempt_can_settle_an_earlier_outcome_and_make_an_edit() {
    let (_, ctx) = fixture();
    let h = ctx.hub.as_ref();
    let base = ok(&ctx, &set("budget", "rules.attempts", json!(1))).await;
    let journal = h.doc_get(JOURNAL).await.unwrap().unwrap();
    h.doc_update(
        JOURNAL,
        json!({"outcome":{
            "base":base["revision"],"id":"earlier",
            "receipt":{"fingerprint":"earlier","result":base}
        }}),
        journal.revision,
    )
    .await
    .unwrap();
    let request = set("next", "tasks_in_hand", json!(2));
    store::apply(h, store::Input::Request(&request))
        .await
        .unwrap();
    assert!(
        h.doc_get(&store::receipt("earlier"))
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(current(&ctx).await["tasks_in_hand"], 2);
}

#[tokio::test]
async fn later_journal_claims_spend_the_budget_and_durable_replies_replay() {
    let (bus, ctx) = fixture();
    let h = ctx.hub.as_ref();
    let budget = set("budget", "rules.attempts", json!(1));
    let base = ok(&ctx, &budget).await;
    let claim = |id: &str| {
        json!({"outcome":{
            "base":base["revision"],"id":id,
            "receipt":{"fingerprint":id,"result":base}
        }})
    };
    let journal = h.doc_get(JOURNAL).await.unwrap().unwrap();
    h.doc_update(JOURNAL, claim("earlier"), journal.revision)
        .await
        .unwrap();

    let request = set("next", "tasks_in_hand", json!(2));
    let mut caller = Box::pin(store::apply(h, store::Input::Request(&request)));
    let point = format!("wrote:{JOURNAL}");
    let first = bus.gate(&point);
    tokio::select! {
        () = first.reached() => {}
        _ = &mut caller => panic!("caller ended before settling the earlier claim"),
    }
    let journal = h.doc_get(JOURNAL).await.unwrap().unwrap();
    h.doc_update(JOURNAL, claim("later"), journal.revision)
        .await
        .unwrap();

    let second = bus.gate(&point);
    first.open();
    tokio::select! {
        () = second.reached() => {}
        _ = &mut caller => panic!("caller ended before spending its attempt on the later claim"),
    }
    let journal = h.doc_get(JOURNAL).await.unwrap().unwrap();
    let pending = h
        .doc_update(JOURNAL, claim("newest"), journal.revision)
        .await
        .unwrap();
    second.open();
    assert_eq!(
        caller.await.unwrap_err().to_string(),
        "rules kept changing, retry"
    );

    let replay = store::apply(h, store::Input::Request(&budget))
        .await
        .unwrap();
    assert!(replay.repeated);
    assert_eq!(h.doc_get(JOURNAL).await.unwrap().unwrap().revision, pending);
}
