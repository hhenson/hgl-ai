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

// The roll-back is done, and rules refused its pin.
async fn refused() -> (Fleet, hgl_ai_kit::Running, Plan, Fake, Message) {
    let (f, running) = memory().await;
    f.seed().await;
    f.pin(&["deploy"]).await;
    let p = f.tick().await;
    let local = Fake::new(true);
    let first = ask(&f, &p, &local, incomplete()).await;
    let r = record(&f).await;
    assert!(r["pending"].is_string() && r["completed"].is_null());
    assert_eq!(rolled_back(&f), 0);
    (f, running, p, local, first)
}

async fn set_pin(f: &Fleet, pin: Value) {
    let h = f.hub("rules");
    let mut doc = h.doc_get(RULES).await.unwrap().unwrap();
    doc.value["pins"]["builder"] = pin;
    f.check("doc.rules.v2", &doc.value);
    h.doc_update(RULES, doc.value, doc.revision).await.unwrap();
}

async fn ended(f: &Fleet, p: &Plan) {
    let r = record(f).await;
    assert_eq!(r["completed"], p.flight.as_ref().unwrap().id());
    assert!(r["pending"].is_null());
    assert_eq!(rolled_back(f), 1);
    assert!(f.tick().await.flight.is_none());
}

#[tokio::test(start_paused = true)]
async fn lost_answer_then_repeated_null_keeps_the_pin_pending() {
    let (f, running) = memory().await;
    f.seed().await;
    f.pin(&["deploy"]).await;
    let p = f.tick().await;
    let local = Fake::new(true);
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
    set_pin(&f, wrong).await;
    let rev = f
        .hub("rules")
        .doc_get(RULES)
        .await
        .unwrap()
        .unwrap()
        .revision;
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
    assert_eq!(std::collections::BTreeSet::from(ids).len(), 3);
    assert_eq!(first.body["value"], m.body["value"]);
    // The write landed but the answer was lost. Read back the pin.
    set_pin(&f, m.body["value"].clone()).await;
    f.apply(&p, &local).await.unwrap();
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

/// Deploy status names the command that sets the pin, and the agent goes on with it.
#[tokio::test(start_paused = true)]
async fn the_pin_that_deploy_status_names_ends_the_roll_back() {
    let (f, running, p, local, _) = refused().await;
    let shown = f.tick().await;
    let way = &shown.ways["builder"];
    assert!(shown.blocked.unwrap().contains(way.as_str()));
    let value = way.strip_prefix("hgl-ai rules set pins.builder '").unwrap();
    let (pin, _) = value.split_once('\'').unwrap();
    set_pin(&f, serde_json::from_str(pin).unwrap()).await;
    f.apply(&p, &local).await.unwrap();
    ended(&f, &p).await;
    running.stop().await.unwrap();
}
