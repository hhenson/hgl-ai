//! Rules refuse an ask for a cause that passes. The hub keeps that answer
//! under its ID for a day.
use super::*;

const SET_RULE: &str = "req.rules.set";

fn incomplete() -> Reply {
    Reply::refused("hub write incomplete, retry with the same request id")
}

async fn record(f: &Fleet) -> Value {
    f.report().await["units"]["builder"].clone()
}

fn rolled_back(f: &Fleet) -> usize {
    let stored = f.memory.as_ref().unwrap().0.stored();
    let event = "evt.deploy.rolled_back";
    stored.iter().filter(|s| s.subject == event).count()
}

async fn ask(f: &Fleet, p: &Plan, local: &Fake, reply: Reply) -> Message {
    let ((), m) = tokio::join!(
        async { f.apply(p, local).await.unwrap() },
        f.reply("rules", SET_RULE, reply)
    );
    m
}

async fn rollback() -> (Fleet, hgl_ai_kit::Running, Plan, Fake) {
    let (f, running) = memory().await;
    f.seed().await;
    f.pin(&["deploy"]).await;
    let p = f.tick().await;
    (f, running, p, Fake::new(true))
}

// The roll-back is done, and rules refused its pin.
async fn refused() -> (Fleet, hgl_ai_kit::Running, Plan, Fake, Message) {
    let (f, running, p, local) = rollback().await;
    let first = ask(&f, &p, &local, incomplete()).await;
    let r = record(&f).await;
    assert!(r["pending"].is_string() && r["completed"].is_null());
    assert_eq!(rolled_back(&f), 0);
    (f, running, p, local, first)
}

async fn set_pin(f: &Fleet, pin: Value) -> u64 {
    let h = f.hub("rules");
    let mut doc = h.doc_get(RULES).await.unwrap().unwrap();
    doc.value["pins"]["builder"] = pin;
    f.check("doc.rules.v2", &doc.value);
    h.doc_update(RULES, doc.value, doc.revision)
        .await
        .unwrap()
        .0
}

async fn answer_changed(f: &Fleet, m: &Message, rev: u64) {
    let reply = Reply::value(json!({"state":"changed","revision":rev}));
    f.hub("rules")
        .answer(m, reply.body(&m.env.id))
        .await
        .unwrap();
}

fn pin_calls(hub: &MemoryHub) -> Vec<String> {
    hub.sent_calls()
        .into_iter()
        .filter(|(kind, _)| kind == SET_RULE)
        .map(|(_, id)| id)
        .collect()
}

async fn ended(f: &Fleet, p: &Plan) {
    let r = record(f).await;
    let order = p.ended.get("demo").or(p.flight.as_ref()).unwrap();
    assert_eq!(r["completed"], order.id());
    assert!(r["pending"].is_null());
    assert_eq!(rolled_back(f), 1);
    let settled = f.tick().await;
    assert!(settled.ended.is_empty());
    assert!(settled.pin_orders.is_empty());
    assert!(settled.flight.is_none());
    // A failed build may still have an override, but its pin needs no repair.
    assert!(
        settled
            .ways
            .get("builder")
            .is_none_or(|way| !way.starts_with("hgl-ai rules set pins."))
    );
}

#[tokio::test(start_paused = true)]
async fn lost_answer_then_repeated_null_keeps_the_pin_pending() {
    let (f, running, p, local) = rollback().await;
    let h = f.hub("rules");
    let mut asks = h.requests("rules").await.unwrap();
    // Stop after the request, before the answer. The old reader answers a replay.
    let req = tokio::select! {
        r = f.apply(&p, &local) => panic!("no answer yet: {r:?}"),
        m = asks.next() => m.unwrap().unwrap(),
    };
    let m = req.message.as_ref().unwrap();
    let pending = record(&f).await["pending"].clone();
    assert_eq!(pending, p.flight.as_ref().unwrap().id());
    assert_eq!(rolled_back(&f), 0);
    let reply = Reply::value(Value::Null).repeated().body(&m.env.id);
    h.answer(m, reply).await.unwrap();
    f.apply(&p, &local).await.unwrap();
    assert_eq!(
        pin_calls(&f.memory.as_ref().unwrap().0),
        [m.env.id.clone(), m.env.id.clone()]
    );
    req.ack().await.unwrap();
    let r = record(&f).await;
    assert_eq!(r["pending"], pending);
    assert_eq!(r["refused_pins"], 1);
    assert!(r["completed"].is_null());
    assert_eq!(rolled_back(&f), 0);
    let retry = ask(&f, &p, &local, Reply::value(json!({"changed":9}))).await;
    assert_ne!(retry.env.id, m.env.id);
    assert_eq!(retry.body, m.body);
    ended(&f, &p).await;
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn changed_without_the_restored_build_keeps_the_pin_pending() {
    let (f, running, p, local, first) = refused().await;
    let mut wrong = first.body["value"].clone();
    wrong["build"] = json!(BUILD);
    let rev = set_pin(&f, wrong).await;
    let reply = Reply::value(json!({"state":"changed","revision":rev}));
    ask(&f, &p, &local, reply).await;
    let r = record(&f).await;
    assert_eq!(r["pending"], p.flight.as_ref().unwrap().id());
    assert!(r["completed"].is_null());
    assert_eq!(rolled_back(&f), 0);
    set_pin(&f, first.body["value"].clone()).await;
    f.apply(&p, &local).await.unwrap();
    ended(&f, &p).await;
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_pin_lifted_during_readback_gets_a_new_request_after_restart() {
    let (f, running, p, local) = rollback().await;
    let mut asks = f.hub("rules").requests("rules").await.unwrap();
    let stop = async {
        let req = asks.next().await.unwrap().unwrap();
        let m = req.message.as_ref().unwrap();
        let rev = set_pin(&f, m.body["value"].clone()).await;
        let verify = f.memory.as_ref().unwrap().0.gate(&format!("get:{RULES}"));
        answer_changed(&f, m, rev).await;
        req.ack().await.unwrap();
        verify.reached().await;
        m.clone()
    };
    let first = tokio::select! {
        r = f.apply(&p, &local) => panic!("expected readback: {r:?}"),
        m = stop => m,
    };
    assert_eq!(record(&f).await["pending"], p.flight.as_ref().unwrap().id());
    assert_eq!(rolled_back(&f), 0);
    f.pin(&["deploy"]).await;
    let next = ask(&f, &p, &local, Reply::value(json!({"changed":1}))).await;
    assert_ne!(first.body["if_revision"], next.body["if_revision"]);
    assert_ne!(first.env.id, next.env.id);
    assert_eq!(first.body["value"], next.body["value"]);
    ended(&f, &p).await;
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_refused_pin_is_asked_again_under_a_new_id() {
    let (f, running, p, local, first) = refused().await;
    let late = Reply::refused("late: received after its until");
    let second = ask(&f, &p, &local, late).await;
    // An agent that ends before the answer keeps the ID.
    let h = f.hub("rules");
    let mut asks = h.requests("rules").await.unwrap();
    let third = tokio::select! {
        r = f.apply(&p, &local) => panic!("no answer yet: {r:?}"),
        m = asks.next() => m.unwrap().unwrap(),
    };
    let m = third.message.as_ref().unwrap().clone();
    let ids = [&first, &second, &m].map(|m| m.env.id.clone());
    assert_eq!(std::collections::BTreeSet::from(ids.clone()).len(), 3);
    assert_eq!(first.body["value"], m.body["value"]);
    // Restart before rules writes. The hub joins the outstanding request.
    let hub = &f.memory.as_ref().unwrap().0;
    let retry = f.apply(&p, &local);
    tokio::pin!(retry);
    tokio::select! {
        r = &mut retry => panic!("no answer yet: {r:?}"),
        () = hub.until(|hub| pin_calls(hub).len() == 4) => {}
    }
    let mut expected = Vec::from(ids);
    expected.push(m.env.id.clone());
    assert_eq!(pin_calls(hub), expected);
    let rev = set_pin(&f, m.body["value"].clone()).await;
    answer_changed(&f, &m, rev).await;
    retry.await.unwrap();
    third.ack().await.unwrap();
    ended(&f, &p).await;
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_pin_that_is_set_or_changed_after_the_refusal_is_kept() {
    for owner in [false, true] {
        let (f, running, p, local, first) = refused().await;
        let mut pin = first.body["value"].clone();
        if owner {
            pin = json!({"version":MAIN,"reason":"go on","by":"owner","at":"20261218T000100Z"});
        }
        set_pin(&f, pin).await;
        tokio::select! {
            r = f.apply(&p, &local) => r.unwrap(),
            _ = f.answer("rules", SET_RULE, Value::Null) => panic!("asked over the pin"),
        }
        if owner {
            assert_eq!(record(&f).await["pending"], p.flight.as_ref().unwrap().id());
            assert_eq!(rolled_back(&f), 0);
            set_pin(&f, first.body["value"].clone()).await;
            f.apply(&p, &local).await.unwrap();
        }
        ended(&f, &p).await;
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn an_older_pin_gives_way_to_the_pin_of_the_roll_back() {
    let (f, running, p, local, _) = refused().await;
    let old = json!({"version":MAIN,"reason":"try it","by":"owner","at":"20261217T000000Z"});
    set_pin(&f, old).await;
    let revision = f.hub("rules").doc_get(RULES).await.unwrap().unwrap();
    let m = ask(&f, &p, &local, Reply::value(json!({"changed":9}))).await;
    assert_eq!(m.body["if_revision"], revision.revision.0);
    ended(&f, &p).await;
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_refused_clear_of_a_restart_hold_is_asked_again() {
    let (mut f, running) = memory().await;
    f.opts.agent = Some(hgl_ai_deploy::local::Config {
        platform: "linux-x86_64".into(),
        units: Default::default(),
        observed: Default::default(),
        reboot: "/reboot".into(),
        lock: "/lock".into(),
    });
    f.seed().await;
    f.pin(&["builder", "deploy"]).await;
    let h = f.hub("rules");
    let mut doc = h.doc_get(RULES).await.unwrap().unwrap();
    let row =
        json!({"id":7,"host":"demo","restart":true,"reason":"kernel","by":"deploy","at":BOOT});
    doc.value["dispatch_hold"] = json!({"next":8,"holds":[row]});
    h.doc_update(RULES, doc.value, doc.revision).await.unwrap();
    let h = f.hub("deploy");
    let mut doc = h.doc_get(HOST).await.unwrap().unwrap();
    doc.value["restarts"]["7"] = json!({"Rebooting":"20261218T010000Z"});
    h.doc_update(HOST, doc.value, doc.revision).await.unwrap();
    let p = f.tick().await;
    let mut ids = std::collections::BTreeSet::new();
    let done = Reply::value(json!({"changed":9}));
    for (reply, state) in [
        (incomplete(), json!({"Rebooting":"20261218T010000Z"})),
        (incomplete(), json!({"Rebooting":"20261218T010000Z"})),
        (done, json!("Done")),
    ] {
        let turn = async {
            let mut store = Store::load(h, "demo").await.unwrap();
            let turn = store.turn(&p, &f.opts, &f.schemas, |_| None);
            assert_eq!(turn.await.unwrap(), None);
        };
        let ((), m) = tokio::join!(turn, f.reply("rules", SET_RULE, reply));
        assert_eq!(m.body["key"], "dispatch_hold.7");
        assert!(ids.insert(m.env.id), "a spent ID");
        assert_eq!(f.report().await["restarts"]["7"], state);
    }
    running.stop().await.unwrap();
}

async fn repair(f: &Fleet, shown: &Plan, local: &Fake) {
    let args = ["deploy", "status", "--stalled"].map(String::from);
    let status = hgl_ai_deploy::command(f.hub("operator"), &args)
        .await
        .unwrap();
    let set = &status["set"];
    let way = set["ways"]["builder"].as_str().expect("missing pin repair");
    assert!(set["blocked"].as_str().unwrap().contains(way));
    let value = way.strip_prefix("hgl-ai rules set pins.builder '").unwrap();
    let (pin, _) = value.split_once('\'').unwrap();
    let pin: Value = serde_json::from_str(pin).unwrap();
    assert_eq!(pin["version"], OLD);
    assert_eq!(pin["build"], BASE);
    set_pin(f, pin).await;
    f.apply(shown, local).await.unwrap();
    ended(f, shown).await;
}

#[tokio::test(start_paused = true)]
async fn the_pin_that_deploy_status_names_ends_the_roll_back() {
    let (f, running, _, local, _) = refused().await;
    repair(&f, &f.tick().await, &local).await;
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_refused_pin_can_be_repaired_after_the_flight_is_lost() {
    let (f, running, _, local, _) = refused().await;
    ways::lose_the_flight(&f).await;
    let shown = f.tick().await;
    assert!(shown.ended.contains_key("demo"));
    assert!(shown.blocked.as_ref().unwrap().contains("rules refuse"));
    repair(&f, &shown, &local).await;
    running.stop().await.unwrap();
}

async fn roll_into_conflict(f: &Fleet, p: &Plan, local: &mut Fake, manual: &Value) {
    local.answer = Some(Default::default());
    let change = async {
        let [asked, answer] = local.answer.as_ref().unwrap();
        asked.notified().await;
        set_pin(f, manual.clone()).await;
        answer.notify_one();
    };
    tokio::select! {
        (r, ()) = async { tokio::join!(f.apply(p, local), change) } => r.unwrap(),
        _ = f.answer("rules", SET_RULE, Value::Null) => panic!("asked over the pin"),
    }
    assert!(pin_calls(&f.memory.as_ref().unwrap().0).is_empty());
    assert_eq!(record(f).await["pending"], p.flight.as_ref().unwrap().id());
    assert_eq!(rolled_back(f), 0);
}

async fn manual_conflict() -> (Fleet, hgl_ai_kit::Running, Plan, Fake, Value) {
    let (f, running, p, mut local) = rollback().await;
    let manual = json!({"version":OLD,"build":BUILD,"reason":"hold","by":"owner","at":BOOT});
    roll_into_conflict(&f, &p, &mut local, &manual).await;
    (f, running, p, local, manual)
}

#[tokio::test(start_paused = true)]
async fn the_ended_order_owns_the_pin_repair_while_the_same_unit_rolls_elsewhere() {
    let (f, running) = memory().await;
    let (p, id) = ends::two_hosts(&f).await;
    let manual = json!({"version":MAIN,"build":BUILD,"reason":"hold","by":"owner","at":BOOT});
    roll_into_conflict(&f, &p, &mut Fake::new(true), &manual).await;
    ways::lose_the_flight(&f).await;
    let shown = f.tick().await;
    assert_eq!(shown.ended["demo"].id(), id);
    let active = shown.flight.as_ref().unwrap().op();
    assert_eq!(active.host, "other");
    assert_eq!(active.unit, "builder");
    let pin = &shown.ways["builder"];
    assert!(pin.starts_with("hgl-ai rules set pins.builder ") && pin.contains(BASE));
    for host in [Some("demo"), None, Some("other")] {
        let mut args = vec!["deploy".into(), "status".into(), "--stalled".into()];
        if let Some(name) = host {
            args.extend(["--host".into(), name.into()]);
        }
        let status = hgl_ai_deploy::command(f.hub("operator"), &args)
            .await
            .unwrap();
        let set = &status["set"];
        assert!(
            set["flight"].is_null(),
            "{host:?} included the healthy flight"
        );
        assert!(
            status["hosts"]["doc.deploy.host.other"].is_null(),
            "{host:?} included other, stall {}",
            set["stalled"]["builder"]
        );
        if host == Some("other") {
            assert!(set["ways"]["builder"].is_null());
            assert!(set["pin_orders"]["builder"].is_null());
            assert!(set["stalled"]["builder"].is_null());
            assert!(set["ended"]["demo"].is_null());
        } else {
            assert_eq!(set["ways"]["builder"], *pin);
            assert_eq!(set["pin_orders"]["builder"], id);
            assert_eq!(set["ended"]["demo"]["signed"]["order"]["id"], id);
            assert_eq!(status["hosts"][HOST]["units"]["builder"]["pending"], id);
        }
    }
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn status_names_the_repair_for_a_manual_conflict_before_any_request() {
    let (f, running, _, local, manual) = manual_conflict().await;
    let shown = f.tick().await;
    let rules = f.hub("rules").doc_get(RULES).await.unwrap().unwrap();
    assert_eq!(rules.value["pins"]["builder"], manual);
    assert!(shown.blocked.as_ref().unwrap().contains("manual pin"));
    repair(&f, &shown, &local).await;
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn restoring_the_set_without_the_flight_keeps_the_pin_repair() {
    let (f, running, p, local, manual) = manual_conflict().await;
    ways::lose_the_flight(&f).await;
    let restored = f.tick().await;
    assert!(restored.flight.is_none());
    let id = p.flight.as_ref().unwrap().id();
    assert_eq!(restored.ended["demo"].id(), id);
    tokio::select! {
        r = f.apply(&restored, &local) => r.unwrap(),
        _ = f.answer("rules", SET_RULE, Value::Null) => panic!("asked over the pin"),
    }
    let shown = f.tick().await;
    assert_eq!(shown.ended["demo"].id(), id);
    assert_eq!(record(&f).await["pending"], id);
    assert_eq!(rolled_back(&f), 0);
    assert!(pin_calls(&f.memory.as_ref().unwrap().0).is_empty());
    let h = f.hub("rules");
    assert_eq!(
        h.doc_get(RULES).await.unwrap().unwrap().value["pins"]["builder"],
        manual
    );
    repair(&f, &shown, &local).await;

    // Leave the repaired builder pin in place and let this host take another order.
    let mut rules = h.doc_get(RULES).await.unwrap().unwrap();
    rules.value["pins"]
        .as_object_mut()
        .unwrap()
        .remove("deploy");
    h.doc_update(RULES, rules.value, rules.revision)
        .await
        .unwrap();
    let next = f.tick().await.flight.unwrap();
    assert_eq!(next.op().unit, "deploy");
    assert_eq!(next.op().host, "demo");
    running.stop().await.unwrap();
}
