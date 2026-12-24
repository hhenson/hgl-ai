//! Each state that holds the rolls has a way past it, and the work then goes on.
use super::*;

const OTHER: &str = "doc.deploy.host.other";

fn unit(p: &Plan) -> Option<&str> {
    p.flight.as_ref().map(|f| f.op().unit.as_str())
}

async fn builder(f: &Fleet) -> Value {
    f.report().await["units"]["builder"].clone()
}

// The order for the builder ends with nothing installed. The other unit rolls, and then
// the builder by a new order.
async fn goes_on(f: &Fleet, first: &Plan, why: &str) {
    let flight = first.flight.as_ref().unwrap().id();
    let r = builder(f).await;
    assert_eq!((&r["state"], &r["build"]), (&json!("idle"), &json!(BASE)));
    assert_eq!(r["completed"], flight);
    assert_eq!(r["failed_builds"], json!([]));
    assert!(r["reason"].as_str().unwrap().contains(why), "{r}");
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.stalled["builder"].contains(why));
    let p = f.tick().await;
    assert_eq!(unit(&p), Some("deploy"));
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let p = f.tick().await;
    assert_eq!(unit(&p), Some("builder"));
    assert_ne!(p.flight.as_ref().unwrap().id(), flight);
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(builder(f).await["build"], BUILD);
}

/// The hub would give the same answer to each ask under the order's ID for a day. The agent
/// has other words under that ID here, so the service refuses it while it is the flight.
#[tokio::test(start_paused = true)]
async fn an_order_whose_confirmation_is_refused_gives_way_to_a_new_one() {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    f.seed().await;
    let p = f.tick().await;
    let (mut agent, _) = Plan::load(f.hub("deploy")).await.unwrap();
    let flight = agent.flight.as_mut().unwrap();
    let mut order = flight.signed.order.clone();
    order.operation.build = FRESH_BUILD.into();
    flight.signed = order.sign(&key.keypair()).unwrap();
    let local = Fake::new(false);
    f.apply(&agent, &local).await.unwrap();
    assert!(local.calls.lock().unwrap().is_empty());
    goes_on(&f, &p, "not confirmed").await;
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_order_that_the_host_does_not_accept_ends_and_the_others_roll() {
    let (mut f, running) = memory().await;
    f.seed().await;
    let p = f.tick().await;
    let keys = f.opts.keys.install.clone();
    let other = Credential::generate("signer").unwrap();
    f.opts.keys.install = vec![other.public_key()];
    let local = Fake::new(false);
    f.apply(&p, &local).await.unwrap();
    assert!(local.calls.lock().unwrap().is_empty());
    f.opts.keys.install = keys;
    goes_on(&f, &p, "signer not authorized").await;
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_helper_without_a_status_does_not_hold_the_others() {
    let (f, running) = memory().await;
    f.seed().await;
    let p = f.tick().await;
    let mut local = Fake::new(false);
    local.mute = true;
    f.apply(&p, &local).await.unwrap();
    assert!(local.calls.lock().unwrap().is_empty());
    goes_on(&f, &p, "no install status").await;
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_install_that_does_not_end_can_be_ended() {
    let (f, mut running) = memory().await;
    let (p, mut local) = interrupted(&f).await;
    local.busy = true;
    f.apply(&p, &local).await.unwrap();
    assert_eq!(builder(&f).await["state"], "installing");
    let clock = &f.memory.as_ref().unwrap().1;
    clock.advance(chrono::Duration::seconds(1200));
    f.apply(&p, &local).await.unwrap();
    let r = builder(&f).await;
    assert_eq!(r["state"], "broken");
    assert_eq!(r["reason"], "the install does not end");
    let flight = p.flight.as_ref().unwrap().id();
    let shown = f.tick().await;
    let way = format!("hgl-ai deploy override end {flight} --reason TEXT");
    assert_eq!(shown.ways["builder"], way);
    assert!(shown.blocked.unwrap().contains(&way));

    // The helper is gone, and the version before is there.
    local.busy = false;
    ends::put(&local, false);
    ends::asked(&f, &mut running, "e1", flight).await;
    f.apply(&f.tick().await, &local).await.unwrap();
    assert_eq!(builder(&f).await["state"], "idle");
    assert!(f.tick().await.flight.is_none());
    let done = ends::outcome(&f, &mut running, "e1", flight).await;
    assert_eq!(done["before"]["flight"], flight);
    assert!(f.tick().await.flight.is_some());
    running.stop().await.unwrap();
}

/// The set was restored without the order that broke the unit there.
#[tokio::test(start_paused = true)]
async fn a_host_that_is_not_idle_holds_no_other_host() {
    let (f, running) = memory().await;
    f.seed().await;
    let mut other = f.report().await;
    other["units"].as_object_mut().unwrap().remove("deploy");
    other["units"]["builder"]["state"] = json!("broken");
    f.hub("deploy").doc_create(OTHER, other).await.unwrap();
    for expected in ["builder", "deploy"] {
        let p = f.tick().await;
        assert_eq!(unit(&p), Some(expected), "{:?}", p.blocked);
        assert_eq!(p.flight.as_ref().unwrap().op().host, "demo");
        f.apply(&p, &Fake::new(false)).await.unwrap();
    }
    let p = f.tick().await;
    assert!(p.flight.is_none());
    let why = &p.stalled["builder"];
    assert!(
        why.contains("host other not idle: builder is broken"),
        "{why}"
    );
    assert!(
        !p.ways.contains_key("builder"),
        "an override cannot go either"
    );
    running.stop().await.unwrap();
}

async fn roll(f: &Fleet, unit: &str, id: &str) {
    let target = format!("{unit}@{MAIN}");
    let args = [
        "deploy", "override", "roll", &target, "--reason", "go on", "--id", id,
    ];
    let args = args.map(String::from);
    hgl_ai_deploy::command(f.hub("operator"), &args)
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_override_that_cannot_go_lets_the_next_one_go() {
    let (f, running) = memory().await;
    f.seed().await;
    f.pin(&["builder", "deploy"]).await;
    f.tick().await;
    roll(&f, "builder", "a-first").await;
    replace(f.hub("builder"), &format!("doc.builder.build.{BUILD}")).await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.blocked.unwrap().contains(BUILD));
    roll(&f, "deploy", "b-second").await;
    let p = f.tick().await;
    assert_eq!(unit(&p), Some("deploy"));
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(
        f.report().await["units"]["deploy"]["build"],
        json!(DEPLOY_BUILD)
    );
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn deploy_status_names_the_hold_of_a_restart_that_is_not_done() {
    let (f, running) = memory().await;
    f.seed().await;
    let h = f.hub("rules");
    let mut doc = h.doc_get(RULES).await.unwrap().unwrap();
    let row =
        json!({"id":7,"host":"demo","restart":true,"reason":"kernel","by":"deploy","at":BOOT});
    doc.value["dispatch_hold"] = json!({"next":8,"holds":[row]});
    h.doc_update(RULES, doc.value, doc.revision).await.unwrap();
    let args = ["deploy", "status"].map(String::from);
    let status = hgl_ai_deploy::command(f.hub("operator"), &args)
        .await
        .unwrap();
    let way = "hgl-ai hold clear 7 --reason TEXT";
    assert_eq!(status["restarts"], json!({"demo":[way]}));
    running.stop().await.unwrap();
}
