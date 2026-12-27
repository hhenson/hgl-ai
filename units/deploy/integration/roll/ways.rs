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

/// The report was lost in the middle of a switch, and then the confirmation is refused.
#[tokio::test(start_paused = true)]
async fn a_half_done_switch_stays_broken_when_its_confirmation_is_refused() {
    let key = Credential::generate("signer").unwrap();
    let (f, mut running) = signed_memory(&key).await;
    f.seed().await;
    let p = f.tick().await;
    let flight = p.flight.as_ref().unwrap().id();
    let (mut agent, _) = Plan::load(f.hub("deploy")).await.unwrap();
    let theirs = agent.flight.as_mut().unwrap();
    let mut order = theirs.signed.order.clone();
    order.operation.build = FRESH_BUILD.into();
    theirs.signed = order.sign(&key.keypair()).unwrap();
    let local = Fake::new(false);
    let (mut candidate, prior) = pair();
    candidate.build = FRESH_BUILD.into();
    *local.image.lock().unwrap() = Inspection::Incomplete { candidate, prior };
    f.apply(&agent, &local).await.unwrap();
    let r = builder(&f).await;
    assert_eq!(r["state"], "broken");
    assert!(r["installed"].is_null());
    let why = r["reason"].as_str().unwrap();
    assert!(why.contains("incomplete install, not confirmed"), "{why}");
    // From here on the service has the same order as the agent.
    let h = f.hub("deploy");
    let (mut set, rev) = Plan::load(h).await.unwrap();
    set.flight = agent.flight.clone();
    set.save(h, rev).await.unwrap();
    let shown = f.tick().await;
    assert_eq!(shown.flight.as_ref().unwrap().id(), flight);
    assert!(shown.ways["builder"].contains(flight));

    ends::asked(&f, &mut running, "e0", flight).await;
    f.apply(&f.tick().await, &local).await.unwrap();
    f.tick().await;
    let refused = ends::outcome(&f, &mut running, "e0", flight).await;
    let why = refused["refusal"].as_str().unwrap();
    assert!(why.contains("the install is not complete"), "{why}");

    ends::put(&local, false);
    ends::asked(&f, &mut running, "e1", flight).await;
    f.apply(&f.tick().await, &local).await.unwrap();
    let r = builder(&f).await;
    assert_eq!((&r["state"], &r["build"]), (&json!("idle"), &json!(BASE)));
    assert_eq!(r["failed_builds"], json!([]));
    assert!(f.tick().await.flight.is_none());
    ends::outcome(&f, &mut running, "e1", flight).await;
    assert!(f.tick().await.flight.is_some());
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
    // The agent has another pass before the service reads the first one.
    for _ in 0..2 {
        f.apply(&p, &local).await.unwrap();
    }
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

/// Else the last look could still have the helper's lock when the order has ended.
#[tokio::test(start_paused = true)]
async fn no_look_before_an_install_may_run_past_the_time_for_all_of_them() {
    let (f, running) = memory().await;
    f.seed().await;
    let p = f.tick().await;
    limits::write_limits(
        &f,
        "inspect_seconds = 20\ninspect_every_seconds = 10\ninspect_once_seconds = 15",
    );
    let mut local = Fake::new(false);
    local.mute = true;
    f.apply(&p, &local).await.unwrap();
    let r = builder(&f).await;
    assert!(r["reason"].as_str().unwrap().contains("no install status"));
    let looks = local.looks.lock().unwrap().clone();
    let seconds = std::time::Duration::from_secs;
    let [first, end] = looks[0];
    assert!(end <= first + seconds(20), "{looks:?}");
    assert!(looks.iter().all(|[_, until]| *until == end), "{looks:?}");
    // One of them began with less than its own time left.
    let [last, _] = looks[looks.len() - 1];
    assert!(last + seconds(15) > end, "{looks:?}");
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

    // The version before is there and healthy, and the helper can still switch.
    ends::put(&local, false);
    ends::asked(&f, &mut running, "e0", flight).await;
    f.apply(&f.tick().await, &local).await.unwrap();
    let shown = f.tick().await;
    assert_eq!(shown.flight.as_ref().unwrap().id(), flight);
    let refused = ends::outcome(&f, &mut running, "e0", flight).await;
    let why = refused["refusal"].as_str().unwrap();
    assert!(why.contains("the install is still under way"), "{why}");
    assert_eq!(builder(&f).await["state"], "broken");

    // The helper is gone.
    local.busy = false;
    ends::asked(&f, &mut running, "e1", flight).await;
    f.apply(&f.tick().await, &local).await.unwrap();
    assert_eq!(builder(&f).await["state"], "idle");
    assert!(f.tick().await.flight.is_none());
    let done = ends::outcome(&f, &mut running, "e1", flight).await;
    assert_eq!(done["before"]["flight"], flight);
    assert!(f.tick().await.flight.is_some());
    running.stop().await.unwrap();
}

/// Its time follows the setting for one call of the helper.
#[tokio::test(start_paused = true)]
async fn an_install_may_take_twice_the_time_of_one_call_of_the_helper() {
    let (f, running) = memory().await;
    let (p, mut local) = interrupted(&f).await;
    limits::write_limits(&f, "helper_seconds = 300");
    local.busy = true;
    f.apply(&p, &local).await.unwrap();
    assert_eq!(builder(&f).await["state"], "installing");
    let clock = &f.memory.as_ref().unwrap().1;
    clock.advance(chrono::Duration::seconds(600));
    f.apply(&p, &local).await.unwrap();
    let r = builder(&f).await;
    assert_eq!(r["state"], "broken");
    assert_eq!(r["reason"], "the install does not end");
    running.stop().await.unwrap();
}

pub(super) async fn lose_the_flight(f: &Fleet) {
    let h = f.hub("deploy");
    let (mut set, rev) = Plan::load(h).await.unwrap();
    assert!(set.flight.take().is_some());
    set.save(h, rev).await.unwrap();
}

/// The set was restored without the order that broke the unit. The report has it.
#[tokio::test(start_paused = true)]
async fn a_unit_broken_by_a_lost_order_goes_on_once_it_is_repaired() {
    let (f, running) = memory().await;
    let (_, flight, local) = ends::broken(&f).await;
    lose_the_flight(&f).await;
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert_eq!(p.ended["demo"].id(), flight);
    // The builder has the wanted version, though not healthy. The other unit waits.
    assert!(p.stalled["deploy"].contains(&flight), "{:?}", p.stalled);
    // The agent looks, and it is not repaired.
    f.apply(&p, &local).await.unwrap();
    assert_eq!(builder(&f).await["state"], "broken");
    assert!(f.tick().await.flight.is_none());

    ends::put(&local, false);
    ends::apply_with_pin(&f, &f.tick().await, &local).await;
    let r = builder(&f).await;
    assert_eq!((&r["state"], &r["build"]), (&json!("idle"), &json!(BASE)));
    assert!(r["order"].is_null());
    let p = f.tick().await;
    assert!(p.ended.is_empty());
    assert_eq!(unit(&p), Some("deploy"));
    running.stop().await.unwrap();
}

/// The restored set has a flight that its host has finished, and other ones after it.
#[tokio::test(start_paused = true)]
async fn a_finished_order_in_a_restored_set_is_dropped() {
    let (f, running) = memory().await;
    f.seed().await;
    let p = f.tick().await;
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let h = f.hub("deploy");
    let mut d = h.doc_get(HOST).await.unwrap().unwrap();
    d.value["units"]["builder"]["completed"] = Value::Null;
    h.doc_update(HOST, d.value, d.revision).await.unwrap();
    let refused = f.apply(&p, &Fake::new(false)).await.unwrap_err();
    assert!(refused.to_string().contains("repeated completed order"));
    // Its build is there, so the order counts as rolled.
    let p = f.tick().await;
    assert_eq!(unit(&p), Some("deploy"));
    assert_eq!(p.wanted["builder"], MAIN);
    running.stop().await.unwrap();
}

/// The same, and the host has gone back to the version before since then. The request of
/// that order ends with it, or each round would give the order again.
#[tokio::test(start_paused = true)]
async fn the_request_of_a_finished_order_in_a_restored_set_ends_with_it() {
    for forced in [false, true] {
        let key = Credential::generate("signer").unwrap();
        let (f, running) = signed_memory(&key).await;
        f.seed().await;
        f.pin(&["builder", "deploy"]).await;
        f.tick().await;
        if forced {
            override_builder(&f, MAIN).await.unwrap();
        } else {
            request_signed_roll(&f, &key, "builder", BUILD).await;
            f.pin(&["deploy"]).await;
        }
        let p = f.tick().await;
        let request = p.flight.as_ref().unwrap().request.clone().unwrap();
        f.apply(&p, &Fake::new(false)).await.unwrap();
        let h = f.hub("deploy");
        let mut d = h.doc_get(HOST).await.unwrap().unwrap();
        let r = &mut d.value["units"]["builder"];
        assert_eq!(r["build"], BUILD);
        r["installed"] = json!(OLD);
        r["build"] = json!(BASE);
        r["completed"] = json!("a-later-one");
        h.doc_update(HOST, d.value, d.revision).await.unwrap();
        f.pin(&["builder", "deploy"]).await;
        let p = f.tick().await;
        assert!(p.flight.is_none() && p.asks.is_empty());
        assert_eq!(p.closed[0].id, request);
        let why = &p.closed[0].reason;
        assert!(why.contains("before the set was restored"), "{why}");
        assert!(f.tick().await.flight.is_none());
        running.stop().await.unwrap();
    }
}

/// An override that both hosts had carried out. The first one still has its build, by a later
/// order, and the other one went back.
#[tokio::test(start_paused = true)]
async fn a_finished_override_in_a_restored_set_does_not_reach_the_other_host() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let host = f.report().await;
    f.hub("deploy").doc_create(OTHER, host).await.unwrap();
    f.pin(&["builder"]).await;
    f.tick().await;
    override_builder(&f, MAIN).await.unwrap();
    let p = f.tick().await;
    let flight = p.flight.as_ref().unwrap();
    assert_eq!(flight.op().host, "demo");
    let request = flight.request.clone().unwrap();
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let h = f.hub("deploy");
    let mut d = h.doc_get(HOST).await.unwrap().unwrap();
    assert_eq!(d.value["units"]["builder"]["build"], BUILD);
    d.value["units"]["builder"]["completed"] = json!("a-later-one");
    h.doc_update(HOST, d.value, d.revision).await.unwrap();
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.asks.is_empty());
    assert_eq!(p.closed[0].id, request);
    assert_eq!(p.wanted["builder"], MAIN);
    assert!(f.tick().await.flight.is_none());
    running.stop().await.unwrap();
}

/// The same, and only the other host had a later order. The set is from before the override's
/// first order, or from the time of that order, which is still the last one of its host.
#[tokio::test(start_paused = true)]
async fn a_restored_set_does_not_give_an_override_over_a_later_roll_back() {
    for under_way in [false, true] {
        let (mut f, running) = memory().await;
        f.seed_builder().await;
        let host = f.report().await;
        f.hub("deploy").doc_create(OTHER, host).await.unwrap();
        f.pin(&["builder"]).await;
        f.tick().await;
        override_builder(&f, MAIN).await.unwrap();
        let (waiting, _) = Plan::load(f.hub("deploy")).await.unwrap();
        let request = waiting.asks.keys().next().unwrap().clone();
        let first = f.tick().await;
        f.apply(&first, &Fake::new(false)).await.unwrap();
        let p = f.tick().await;
        let second = p.flight.as_ref().unwrap();
        assert_eq!(second.op().host, "other");
        assert_eq!(second.request.as_ref(), Some(&request));
        let mut outcome = json!({"state":"running","signer":"install/signer",
            "operation":second.op(),"repeated":false});
        f.opts.host = "other".into();
        f.apply(&p, &Fake::new(false)).await.unwrap();
        assert!(f.tick().await.asks.is_empty());

        // An order rolls the other host back.
        let h = f.hub("deploy");
        let mut d = h.doc_get(OTHER).await.unwrap().unwrap();
        let r = &mut d.value["units"]["builder"];
        assert_eq!(r["build"], BUILD);
        let later = format!("{:012}-{:064x}", 9, 9);
        for (key, old, new) in [("version", MAIN, OLD), ("build", BUILD, BASE)] {
            assert_eq!(outcome["operation"][key], old);
            outcome["operation"][key] = json!(new);
        }
        outcome["operation"]["prior"] = json!(MAIN);
        r["journal"]["results"][&later] = outcome;
        r["installed"] = json!(OLD);
        r["build"] = json!(BASE);
        r["completed"] = json!(later);
        h.doc_update(OTHER, d.value, d.revision).await.unwrap();

        let restored = if under_way { first } else { waiting };
        let (_, rev) = Plan::load(h).await.unwrap();
        restored.save(h, rev).await.unwrap();
        let p = f.tick().await;
        assert!(p.flight.is_none() && p.asks.is_empty());
        assert_eq!(p.closed[0].id, request);
        let why = &p.closed[0].reason;
        assert!(why.contains("set was restored"), "{why}");

        // The operator can ask for it again at once.
        override_builder(&f, MAIN).await.unwrap();
        let p = f.tick().await;
        assert_eq!(p.flight.as_ref().unwrap().op().host, "other");
        running.stop().await.unwrap();
    }
}

/// The first order of an override ended before the host took it, and the next one was rolled
/// back. The restored set has the first one.
#[tokio::test(start_paused = true)]
async fn an_order_that_never_began_does_not_come_back_with_a_restored_set() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    f.pin(&["builder"]).await;
    f.tick().await;
    override_builder(&f, MAIN).await.unwrap();
    let first = f.tick().await;
    let flight = first.flight.as_ref().unwrap();
    let request = flight.request.clone().unwrap();
    let mut mute = Fake::new(false);
    mute.mute = true;
    f.apply(&first, &mute).await.unwrap();
    assert_eq!(builder(&f).await["completed"], flight.id());
    assert!(f.tick().await.flight.is_none());
    let p = f.tick().await;
    let next = p.flight.as_ref().unwrap();
    assert_eq!(next.request.as_ref(), Some(&request));
    assert_ne!(next.id(), flight.id());
    // The roll-back sets a pin only where the operator has none.
    f.pin(&[]).await;
    ends::apply_with_pin(&f, &p, &Fake::new(true)).await;
    f.pin(&["builder"]).await;
    assert!(f.tick().await.asks.is_empty());
    let r = builder(&f).await;
    assert_eq!(
        (&r["build"], &r["completed"]),
        (&json!(BASE), &json!(next.id()))
    );
    assert!(r["journal"]["results"][next.id()].is_object());

    let h = f.hub("deploy");
    let (_, rev) = Plan::load(h).await.unwrap();
    first.save(h, rev).await.unwrap();
    // The agent sees the restored set before the service has its round.
    let local = Fake::new(false);
    f.apply(&first, &local).await.unwrap();
    assert!(local.calls.lock().unwrap().is_empty());
    assert_eq!(builder(&f).await["completed"], next.id());
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.asks.is_empty());
    assert_eq!(p.closed[0].id, request);

    override_builder(&f, MAIN).await.unwrap();
    assert!(f.tick().await.flight.is_some());
    running.stop().await.unwrap();
}

/// The restored set names an older order of the unit that is in the middle of a later one,
/// as its flight or as an ended one.
#[tokio::test(start_paused = true)]
async fn an_older_order_in_a_restored_set_does_not_hide_the_one_under_way() {
    for ended in [false, true] {
        let key = Credential::generate("signer").unwrap();
        let (f, running) = signed_memory(&key).await;
        let (first, local) = interrupted(&f).await;
        ends::put(&local, true);
        let live = first.flight.as_ref().unwrap();
        let mut older = live.clone();
        let mut order = live.signed.order.clone();
        order.id = format!("{:064x}", 7);
        older.signed = order.sign(&key.keypair()).unwrap();

        let h = f.hub("deploy");
        let mut d = h.doc_get(HOST).await.unwrap().unwrap();
        let r = &mut d.value["units"]["builder"];
        r["completed"] = json!("one-between");
        r["journal"]["results"][older.id()] = json!({"state":"running",
            "signer":"install/signer","operation":older.op(),"repeated":false});
        h.doc_update(HOST, d.value, d.revision).await.unwrap();
        let (mut set, rev) = Plan::load(h).await.unwrap();
        set.flight = None;
        if ended {
            set.ended.insert("demo".into(), older);
        } else {
            set.flight = Some(older);
        }
        set.save(h, rev).await.unwrap();

        // The agent sees the restored set before the service has its round.
        let (restored, _) = Plan::load(h).await.unwrap();
        let calls = local.calls.lock().unwrap().clone();
        f.apply(&restored, &local).await.unwrap();
        assert_eq!(*local.calls.lock().unwrap(), calls);
        let r = builder(&f).await;
        assert_eq!(r["state"], "installing");
        assert_eq!(r["order"]["signed"], json!(live.signed));

        let p = f.tick().await;
        assert!(p.flight.is_none());
        assert_eq!(p.ended["demo"].id(), live.id());
        f.apply(&p, &local).await.unwrap();
        let r = builder(&f).await;
        assert_eq!((&r["state"], &r["build"]), (&json!("idle"), &json!(BASE)));
        assert_eq!(r["completed"], live.id());
        let p = f.tick().await;
        assert!(p.ended.is_empty() && p.flight.is_some());
        running.stop().await.unwrap();
    }
}

/// The order that the restored set does not have is in the middle of its install: it is
/// taken back, and rolls again.
#[tokio::test(start_paused = true)]
async fn a_lost_order_under_way_is_taken_back_and_the_host_goes_on() {
    let (f, running) = memory().await;
    let (first, local) = interrupted(&f).await;
    ends::put(&local, true);
    lose_the_flight(&f).await;
    let p = f.tick().await;
    let flight = first.flight.as_ref().unwrap().id();
    assert_eq!(p.ended["demo"].id(), flight);
    f.apply(&p, &local).await.unwrap();
    let r = builder(&f).await;
    assert_eq!((&r["state"], &r["build"]), (&json!("idle"), &json!(BASE)));
    assert_eq!(r["failed_builds"], json!([]));
    assert_eq!(r["completed"], flight);
    let p = f.tick().await;
    assert!(p.ended.is_empty() && p.flight.is_some());
    running.stop().await.unwrap();
}

/// The restored set does not have the order that broke the unit, and nor has the report of
/// an older agent.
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
    // Its report is gone, and the hold is still there.
    let h = f.hub("deploy");
    let rev = h.doc_get(HOST).await.unwrap().unwrap().revision;
    h.doc_delete(HOST, rev).await.unwrap();
    let status = hgl_ai_deploy::command(f.hub("operator"), &args)
        .await
        .unwrap();
    assert_eq!(status["restarts"], json!({"demo":[way]}));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_restart_whose_hold_is_cleared_first_does_not_wait() {
    let (f, running) = memory().await;
    f.seed().await;
    let args = ["restart", "demo"].map(String::from);
    let (result, ()) = tokio::join!(hgl_ai_deploy::command(f.hub("deploy"), &args), async {
        let hold = f
            .answer("rules", "req.rules.set", json!({"changed":2}))
            .await;
        let h = f.hub("rules");
        for holds in [json!([hold.body["value"]]), json!([])] {
            let rev = h.doc_get(RULES).await.unwrap().unwrap().revision;
            let rules = json!({"dispatch_hold":{"next":2,"holds":holds}});
            h.doc_update(RULES, rules, rev).await.unwrap();
        }
    });
    let why = result.unwrap_err().to_string();
    assert!(
        why.contains("see `restarts` of demo in `hgl-ai deploy status`"),
        "{why}"
    );
    assert_eq!(f.report().await["restarts"], json!({}));
    running.stop().await.unwrap();
}

/// The bridge has stopped for the hold, so the agent restarts the host also without it. Not
/// on a host that has no bridge any more.
#[tokio::test(start_paused = true)]
async fn a_restart_that_the_bridge_answered_is_waited_for_without_its_hold() {
    for kept in [true, false] {
        let (f, running) = memory().await;
        f.seed().await;
        let h = f.hub("deploy");
        let mut d = h.doc_get(HOST).await.unwrap().unwrap();
        d.value["services"] = json!(["bridge"]);
        h.doc_update(HOST, d.value, d.revision).await.unwrap();
        let (mut set, rev) = Plan::load(h).await.unwrap();
        let answer = json!({"outcome":"stopped","boot":BOOT});
        let answers = set.drains.entry("demo".into()).or_default();
        answers.insert(1, answer);
        set.save(h, rev).await.unwrap();
        let args = ["restart", "demo"].map(String::from);
        let rules = f.hub("rules");
        let mut asked = rules.requests("rules").await.unwrap();
        let (result, ()) = tokio::join!(hgl_ai_deploy::command(h, &args), async {
            let request = asked.next().await.unwrap().unwrap();
            let m = request.message.as_ref().unwrap();
            assert_eq!(m.body["key"], "dispatch_hold.1");
            // Set and cleared before the command has its answer.
            for holds in [json!([m.body["value"]]), json!([])] {
                let rev = rules.doc_get(RULES).await.unwrap().unwrap().revision;
                let doc = json!({"dispatch_hold":{"next":2,"holds":holds}});
                rules.doc_update(RULES, doc, rev).await.unwrap();
            }
            let reply = Reply::value(json!({"changed":2})).body(&m.env.id);
            rules.answer(m, reply).await.unwrap();
            request.ack().await.unwrap();
            let mut d = h.doc_get(HOST).await.unwrap().unwrap();
            if kept {
                d.value["restarts"]["1"] = json!({"Rebooting":BOOT});
            } else {
                d.value["services"] = json!([]);
            }
            h.doc_update(HOST, d.value, d.revision).await.unwrap();
        });
        if kept {
            assert_eq!(result.unwrap()["restart"]["Rebooting"], BOOT);
        } else {
            let why = result.unwrap_err().to_string();
            assert!(why.contains("has not reported a restart"), "{why}");
        }
        running.stop().await.unwrap();
    }
}

/// An override refuses a build whose record was replaced, also where the set knows it only as
/// passed.
#[tokio::test(start_paused = true)]
async fn deploy_status_asks_for_a_replaced_build_and_not_for_its_roll() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    replace(f.hub("builder"), &format!("doc.builder.build.{BUILD}")).await;
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert_eq!(p.retries.keys().collect::<Vec<_>>(), [BUILD]);
    assert_eq!(p.ways["builder"], format!("hgl-ai build again {BUILD}"));
    // Builder has accepted, so there is nothing to ask for.
    let (p, _) = tokio::join!(
        f.tick(),
        f.answer(
            "builder",
            "req.builder.again",
            json!({"id":"20261218-191001-abcdef"})
        )
    );
    assert!(p.stalled.contains_key("builder"));
    assert!(!p.ways.contains_key("builder"), "{:?}", p.ways);
    running.stop().await.unwrap();
}

/// Its record shows that a step is missing, so only a fresh build helps. A record that cannot
/// be read shows nothing.
#[tokio::test(start_paused = true)]
async fn deploy_status_asks_for_a_fresh_build_where_the_passed_one_is_incomplete() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let (build, run) = fresh_pair(&f).await;
    short_result(&f, build).await;
    f.result(run).await;
    let p = f.tick().await;
    assert!(p.stalled["builder"].contains("incomplete work"));
    let way = format!("hgl-ai build override fresh {FRESH_BUILD} --reason TEXT");
    assert_eq!(p.ways["builder"], way);

    let h = f.hub("builder");
    let key = format!("doc.builder.build.{FRESH_BUILD}");
    let rev = h.doc_get(&key).await.unwrap().unwrap().revision;
    h.doc_delete(&key, rev).await.unwrap();
    let p = f.tick().await;
    assert!(p.stalled.contains_key("builder"));
    assert!(!p.ways.contains_key("builder"), "{:?}", p.ways);
    running.stop().await.unwrap();
}
