//! `override end FLIGHT`: a flight that cannot end by itself is ended (hgl-ai#3012).
use super::*;
use hgl_ai_kit::Running;

const OTHER: &str = "doc.deploy.host.other";
const PIN: &str = "req.rules.set";

async fn end(f: &Fleet, id: &str, flight: &str) -> Result<Value> {
    let args = [
        "deploy", "override", "end", flight, "--reason", "repaired", "--id", id,
    ];
    let args = args.map(String::from);
    hgl_ai_deploy::command(f.hub("operator"), &args).await
}

fn advance(f: &Fleet, seconds: i64) {
    let clock = &f.memory.as_ref().unwrap().1;
    clock.advance(chrono::Duration::seconds(seconds));
}

// The kit has asked the unit about this request once more, or has answered it.
async fn seen(running: &mut Running, id: &str, times: usize) {
    let count = |s: &hgl_ai_kit::service::Status| {
        s.deferred
            .iter()
            .chain(&s.answered)
            .filter(|i| *i == id)
            .count()
    };
    running.wait(|s| count(s) >= times).await;
}

/// Ask for the end, which waits. Later the kit asks the unit again.
pub(super) async fn asked(f: &Fleet, running: &mut Running, id: &str, flight: &str) {
    let (pending, ()) = tokio::join!(end(f, id, flight), async {
        seen(running, id, 1).await;
        advance(f, 31);
        seen(running, id, 2).await;
    });
    assert_eq!(pending.unwrap(), json!({"id":id,"state":"pending"}));
    assert!(record(f, id).await.is_none());
}

async fn record(f: &Fleet, id: &str) -> Option<Value> {
    let name = format!("doc.deploy.override.{id}");
    let doc = f.hub("deploy").doc_get(&name).await.unwrap();
    doc.map(|d| d.value)
}

/// The record, once the request is decided. The same request is answered by it.
pub(super) async fn outcome(f: &Fleet, running: &mut Running, id: &str, flight: &str) -> Value {
    let times = running
        .status()
        .deferred
        .iter()
        .filter(|i| *i == id)
        .count();
    advance(f, 31);
    seen(running, id, times + 1).await;
    let record = record(f, id).await.expect("a decision");
    let again = end(f, id, flight).await;
    match record["refusal"].as_str() {
        Some(why) => assert!(again.unwrap_err().to_string().contains(why)),
        None => assert_eq!(again.unwrap()["state"], "done"),
    }
    // The record is what answers from now on.
    assert!(f.tick().await.ends.is_empty());
    record
}

async fn unit(f: &Fleet) -> Value {
    f.report().await["units"]["builder"].clone()
}

async fn edit(f: &Fleet, name: &str, change: impl FnOnce(&mut Value)) {
    let h = f.hub("deploy");
    let mut d = h.doc_get(name).await.unwrap().unwrap();
    change(&mut d.value);
    h.doc_update(name, d.value, d.revision).await.unwrap();
}

pub(super) fn put(local: &Fake, main_in: bool) {
    let main = Image {
        version: MAIN.into(),
        build: BUILD.into(),
    };
    let base = Image {
        version: OLD.into(),
        build: BASE.into(),
    };
    let (installed, previous) = if main_in { (main, base) } else { (base, main) };
    *local.image.lock().unwrap() = Inspection::Complete {
        installed,
        previous: Some(previous),
    };
}

/// The new version fails its health check, and so does the roll-back.
pub(super) async fn broken(f: &Fleet) -> (Plan, String, Fake) {
    f.seed().await;
    let p = f.tick().await;
    let mut local = Fake::new(true);
    local.broken = true;
    f.apply(&p, &local).await.unwrap();
    assert_eq!(unit(f).await["state"], "broken");
    let flight = p.flight.as_ref().unwrap().id().to_owned();
    (p, flight, local)
}

pub(super) async fn apply_with_pin(f: &Fleet, p: &Plan, local: &Fake) {
    let ((), pin) = tokio::join!(
        async { f.apply(p, local).await.unwrap() },
        f.answer("rules", PIN, json!({"changed":1}))
    );
    assert_eq!(pin.body["key"], "pins.builder");
    assert_eq!(pin.body["value"]["build"], BASE);
    assert_eq!(pin.body["value"]["reason"], "daemon verification failed");
}

#[tokio::test(start_paused = true)]
async fn a_repaired_unit_ends_its_flight_and_the_next_roll_starts() {
    let (f, mut running) = memory().await;
    let (_, flight, local) = broken(&f).await;
    assert!(f.tick().await.blocked.unwrap().contains("broken"));
    // The build stays failed, whatever becomes of its roll-back.
    assert_eq!(unit(&f).await["failed_builds"], json!([BUILD]));

    // Not repaired: refused with the reason, and the stop stays.
    asked(&f, &mut running, "e1", &flight).await;
    let calls = local.calls.lock().unwrap().len();
    f.apply(&f.tick().await, &local).await.unwrap();
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().id(), flight);
    let refused = outcome(&f, &mut running, "e1", &flight).await;
    let why = refused["refusal"].as_str().unwrap();
    assert!(why.contains("builder on demo is still broken"), "{why}");
    assert!(why.contains("not healthy"), "{why}");
    assert_eq!(unit(&f).await["state"], "broken");

    put(&local, false);
    asked(&f, &mut running, "e2", &flight).await;
    apply_with_pin(&f, &f.tick().await, &local).await;
    let made = local.calls.lock().unwrap()[calls..].to_vec();
    assert_eq!(made, ["health", "health"], "the agent only looks");
    let r = unit(&f).await;
    assert_eq!((&r["state"], &r["build"]), (&json!("idle"), &json!(BASE)));
    assert_eq!(r["failed_builds"], json!([BUILD]));
    assert!(f.tick().await.flight.is_none());
    let done = outcome(&f, &mut running, "e2", &flight).await;
    let before = &done["before"];
    assert_eq!(before["flight"], json!(flight));
    assert_eq!(
        (&before["unit"], &before["host"]),
        (&json!("builder"), &json!("demo"))
    );
    let next = f.tick().await.flight.expect("the next roll");
    assert_eq!(next.op().unit, "deploy");
    running.stop().await.unwrap();
}

/// A large report drops the outcome of the broken order to make room. The repair still
/// pins the version before and says that the order was rolled back.
#[tokio::test(start_paused = true)]
async fn a_broken_order_whose_outcome_made_room_still_ends_with_its_pin() {
    let (f, mut running) = memory().await;
    let (_, flight, local) = broken(&f).await;
    edit(&f, HOST, |v| {
        let mut host: Host = serde_json::from_value(v.clone()).unwrap();
        let journal = &mut host.units.get_mut("builder").unwrap().journal;
        journal.retire(&flight);
        assert!(!journal.results.contains_key(&flight));
        *v = json!(host);
    })
    .await;
    put(&local, false);
    asked(&f, &mut running, "e1", &flight).await;
    apply_with_pin(&f, &f.tick().await, &local).await;
    let r = unit(&f).await;
    assert_eq!((&r["state"], &r["build"]), (&json!("idle"), &json!(BASE)));
    // It completes once the event is out.
    assert_eq!(r["completed"], json!(flight));
    assert_eq!(r["rollback"]["build"], BUILD);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn repair_on_the_candidate_clears_the_timed_out_install() {
    let (f, mut running) = memory().await;
    f.seed_builder().await;
    let p = f.tick().await;
    let flight = p.flight.as_ref().unwrap().id().to_owned();
    let mut local = Fake::new(false);
    local.install_timeout = true;
    local.busy = true;
    f.apply(&p, &local).await.unwrap();
    let limit = hgl_ai_deploy::limits::Limits::default().helper_seconds * 2;
    advance(&f, limit.try_into().unwrap());
    f.apply(&p, &local).await.unwrap();
    let broken = unit(&f).await;
    assert_eq!(broken["state"], "broken");
    assert_eq!(broken["install_failure"], "install timed out");
    local.busy = false;
    put(&local, true);
    asked(&f, &mut running, "e1", &flight).await;
    f.apply(&f.tick().await, &local).await.unwrap();
    let repaired = unit(&f).await;
    assert_eq!(repaired["state"], "idle");
    assert_eq!(repaired["build"], BUILD);
    assert!(repaired["reason"].is_null());
    assert!(repaired["install_failure"].is_null());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_unit_repaired_on_the_new_version_ends_its_flight_as_rolled() {
    let (f, mut running) = memory().await;
    let (_, flight, _) = broken(&f).await;
    asked(&f, &mut running, "e1", &flight).await;
    let local = Fake::new(false);
    put(&local, true);
    // Nobody answers for the rules: there is no pin.
    f.apply(&f.tick().await, &local).await.unwrap();
    let r = unit(&f).await;
    assert_eq!((&r["state"], &r["build"]), (&json!("idle"), &json!(BUILD)));
    assert_eq!(r["failed_builds"], json!([BUILD]));
    f.tick().await;
    let done = outcome(&f, &mut running, "e1", &flight).await;
    assert_eq!(done["before"]["build"], BUILD);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_order_that_broke_before_its_install_ends_without_a_pin() {
    let (f, mut running) = memory().await;
    f.seed_builder().await;
    let p = f.tick().await;
    let local = Fake::new(false);
    let (candidate, prior) = pair();
    *local.image.lock().unwrap() = Inspection::Incomplete {
        candidate: prior,
        prior: candidate,
    };
    f.apply(&p, &local).await.unwrap();
    assert_eq!(unit(&f).await["state"], "broken");
    let flight = p.flight.unwrap().id().to_owned();
    put(&local, false);
    asked(&f, &mut running, "e1", &flight).await;
    f.apply(&f.tick().await, &local).await.unwrap();
    let r = unit(&f).await;
    assert_eq!((&r["state"], &r["build"]), (&json!("idle"), &json!(BASE)));
    assert_eq!(
        (&r["installed"], &r["failed_builds"]),
        (&json!(OLD), &json!([]))
    );
    f.tick().await;
    let done = outcome(&f, &mut running, "e1", &flight).await;
    assert_eq!(done["before"]["flight"], json!(flight));
    running.stop().await.unwrap();
}

/// The builder also runs on `other`. The flight is for `demo`.
pub(super) async fn two_hosts(f: &Fleet) -> (Plan, String) {
    f.seed_builder().await;
    let host = f.report().await;
    f.hub("deploy").doc_create(OTHER, host).await.unwrap();
    let p = f.tick().await;
    let flight = p.flight.as_ref().unwrap();
    assert_eq!(flight.op().host, "demo");
    let id = flight.id().to_owned();
    (p, id)
}

/// `other` reports again, and `demo` has been silent for longer than the limit.
pub(super) async fn demo_goes(f: &Fleet) -> Plan {
    f.tick().await;
    advance(f, 901);
    edit(f, OTHER, |v| v["updated_at"] = json!(BOOT)).await;
    f.tick().await
}

fn missing(p: &Plan, host: &str) -> bool {
    p.health.active[host].contains(&format!("missing-round-{MAIN}"))
}

#[tokio::test(start_paused = true)]
async fn a_gone_host_loses_its_flight_and_the_others_roll() {
    // Its agent is silent before the request, or only after it.
    for before in [true, false] {
        let (f, mut running) = memory().await;
        let (first, flight) = two_hosts(&f).await;
        if before {
            assert!(missing(&demo_goes(&f).await, "demo"));
        }
        asked(&f, &mut running, "e1", &flight).await;
        let p = match before {
            true => f.tick().await,
            false => demo_goes(&f).await,
        };
        assert!(missing(&p, "demo") && !missing(&p, "other"));
        assert_eq!(p.ended["demo"].id(), flight);
        let done = outcome(&f, &mut running, "e1", &flight).await;
        assert_eq!(done["before"]["host"], "demo");
        let p = f.tick().await;
        assert_eq!(p.flight.as_ref().unwrap().op().host, "other");

        // The late agent has the old set, and then the new one.
        let local = Fake::new(false);
        let inactive = f.apply(&first, &local).await.unwrap_err();
        assert!(inactive.to_string().contains("inactive signed order"));
        f.apply(&p, &local).await.unwrap();
        assert!(!local.calls.lock().unwrap().contains(&"install"));
        let r = unit(&f).await;
        assert_eq!(
            (&r["build"], &r["completed"]),
            (&json!(BASE), &json!(flight))
        );
        assert_eq!(r["failed_builds"], json!([]));
        assert!(f.tick().await.ended.is_empty());
        running.stop().await.unwrap();
    }
}

/// The order of an override ended while its host was gone, and another host had a later one.
/// Then the set is restored, and the host returns before the service has a round.
#[tokio::test(start_paused = true)]
async fn a_host_that_returns_to_a_restored_set_does_not_begin_its_ended_order() {
    let (mut f, mut running) = memory().await;
    f.seed_builder().await;
    let host = f.report().await;
    f.hub("deploy").doc_create(OTHER, host).await.unwrap();
    f.pin(&["builder"]).await;
    f.tick().await;
    override_builder(&f, MAIN).await.unwrap();
    let first = f.tick().await;
    let flight = first.flight.as_ref().unwrap();
    assert_eq!(flight.op().host, "demo");
    let (id, request) = (flight.id(), flight.request.clone().unwrap());
    demo_goes(&f).await;
    asked(&f, &mut running, "e1", id).await;
    assert_eq!(f.tick().await.ended["demo"].id(), id);
    outcome(&f, &mut running, "e1", id).await;
    f.pin(&[]).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().host, "other");
    f.opts.host = "other".into();
    f.apply(&p, &Fake::new(false)).await.unwrap();
    f.opts.host = "demo".into();
    f.pin(&["builder"]).await;

    let h = f.hub("deploy");
    let (_, rev) = Plan::load(h).await.unwrap();
    first.save(h, rev).await.unwrap();
    // Only the other host's report shows the later order, and at first nobody can read it.
    let report = h.doc_get(OTHER).await.unwrap().unwrap().value;
    edit(&f, OTHER, |v| v["updated_at"] = json!("unreadable")).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().id(), id);
    let why = p.blocked.as_ref().unwrap();
    assert!(why.contains("unreadable host reports for other"), "{why}");
    let local = Fake::new(false);
    for readable in [false, true] {
        if readable {
            edit(&f, OTHER, |v| *v = report.clone()).await;
        }
        f.apply(&p, &local).await.unwrap();
        assert!(local.calls.lock().unwrap().is_empty(), "{readable}");
        let r = unit(&f).await;
        assert_eq!((&r["state"], &r["build"]), (&json!("idle"), &json!(BASE)));
        assert!(r["completed"].is_null() && r["order"].is_null());
    }
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.asks.is_empty());
    assert_eq!(p.closed[0].id, request);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_host_that_returns_broken_gets_no_order_until_it_is_repaired() {
    let key = Credential::generate("signer").unwrap();
    let (mut f, mut running) = signed_memory(&key).await;
    let (p, flight) = two_hosts(&f).await;
    // The old version is back, but its service is not.
    let local = Fake::new(true);
    *local.unsettled.lock().unwrap() = usize::MAX;
    f.apply(&p, &local).await.unwrap();
    advance(&f, 300);
    f.apply(&p, &local).await.unwrap();
    let r = unit(&f).await;
    assert_eq!((&r["state"], &r["build"]), (&json!("broken"), &json!(BASE)));
    let (candidate, prior) = pair();
    *local.image.lock().unwrap() = Inspection::Incomplete { candidate, prior };
    demo_goes(&f).await;
    asked(&f, &mut running, "e1", &flight).await;
    // The request and the ended flight outlive the service.
    running.stop().await.unwrap();
    let mut running = limits::start(&f, &key).await;
    let p = f.tick().await;
    assert_eq!(p.ended["demo"].id(), flight);
    advance(&f, 31);
    seen(&mut running, "e1", 1).await;
    assert!(record(&f, "e1").await.unwrap()["refusal"].is_null());

    // It is back, still broken. Only the other host gets the order.
    for _ in 0..2 {
        f.apply(&f.tick().await, &local).await.unwrap();
        let r = unit(&f).await;
        assert_eq!(r["state"], "broken");
        assert_eq!(r["repair"]["refused"], "the install is not complete");
    }
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().host, "other");
    f.opts.host = "other".into();
    f.apply(&p, &Fake::new(false)).await.unwrap();
    f.opts.host = "demo".into();
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert!(p.stalled["builder"].contains(&flight), "{:?}", p.stalled);

    put(&local, false);
    apply_with_pin(&f, &p, &local).await;
    assert_eq!(unit(&f).await["state"], "idle");
    assert!(f.tick().await.ended.is_empty());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_ended_order_that_was_installed_is_taken_back_without_a_pin() {
    taken_back(false).await;
}

/// The host is back before its install has ended, and that takes longer than it may.
#[tokio::test(start_paused = true)]
async fn an_ended_order_is_taken_back_also_after_the_time_for_its_install() {
    taken_back(true).await;
}

async fn taken_back(late: bool) {
    let (f, mut running) = memory().await;
    let (p, flight) = two_hosts(&f).await;
    let mut local = Fake::new(false);
    local.busy = true;
    f.apply(&p, &local).await.unwrap();
    assert_eq!(unit(&f).await["state"], "installing");
    demo_goes(&f).await;
    asked(&f, &mut running, "e1", &flight).await;
    let p = f.tick().await;
    assert_eq!(p.ended["demo"].id(), flight);
    if late {
        advance(&f, 1200);
        for _ in 0..2 {
            f.apply(&p, &local).await.unwrap();
            let r = unit(&f).await;
            assert_eq!(r["state"], "broken");
            assert_eq!(r["reason"], "the install does not end");
        }
        // The helper ends in the middle of a pass, with the new version healthy.
        local.busy = false;
        *local.busy_looks.lock().unwrap() = 1;
        f.apply(&p, &local).await.unwrap();
        assert_eq!(unit(&f).await["state"], "broken");
        // The journal drops the order to make room, and the withdrawal is interrupted.
        edit(&f, HOST, |v| {
            let mut host: Host = serde_json::from_value(v.clone()).unwrap();
            host.units
                .get_mut("builder")
                .unwrap()
                .journal
                .retire(&flight);
            *v = json!(host);
        })
        .await;
        // The helper gives no status for the whole time of one look, and somewhat longer.
        *local.unavailable.lock().unwrap() = (40, false);
        f.apply(&p, &local).await.unwrap();
        let r = unit(&f).await;
        assert_eq!(r["state"], "broken");
        assert_eq!(r["reason"], "install status unavailable");
        *local.unsettled.lock().unwrap() = 1;
        f.apply(&p, &local).await.unwrap();
        assert_eq!(unit(&f).await["state"], "rolling_back");
    }
    local.busy = false;
    f.apply(&p, &local).await.unwrap();
    assert_eq!(
        *local.calls.lock().unwrap(),
        ["check", "install", "rollback", "health"]
    );
    let r = unit(&f).await;
    assert_eq!((&r["state"], &r["build"]), (&json!("idle"), &json!(BASE)));
    assert_eq!(
        (&r["failed_builds"], &r["completed"]),
        (&json!([]), &json!(flight))
    );
    running.stop().await.unwrap();
}

/// The helper was silent for the whole time of a look, and its install did not commit. The
/// version before is known again, so the host gets its next order.
#[tokio::test(start_paused = true)]
async fn a_host_gets_orders_again_after_a_helper_without_a_status_left_the_old_version() {
    let (mut f, mut running) = memory().await;
    let (p, flight) = two_hosts(&f).await;
    let mut local = Fake::new(false);
    local.busy = true;
    f.apply(&p, &local).await.unwrap();
    demo_goes(&f).await;
    asked(&f, &mut running, "e1", &flight).await;
    let p = f.tick().await;
    assert_eq!(p.ended["demo"].id(), flight);
    local.busy = false;
    *local.unavailable.lock().unwrap() = (40, false);
    f.apply(&p, &local).await.unwrap();
    let r = unit(&f).await;
    assert_eq!(r["state"], "broken");
    assert!(r["installed"].is_null());

    put(&local, false);
    f.apply(&p, &local).await.unwrap();
    let r = unit(&f).await;
    assert_eq!((&r["state"], &r["build"]), (&json!("idle"), &json!(BASE)));
    assert_eq!(
        (&r["installed"], &r["completed"]),
        (&json!(OLD), &json!(flight))
    );
    assert_eq!(*local.calls.lock().unwrap(), ["check", "install"]);

    let p = f.tick().await;
    assert!(p.ended.is_empty());
    assert_eq!(p.flight.as_ref().unwrap().op().host, "other");
    f.opts.host = "other".into();
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let p = f.tick().await;
    let next = p.flight.as_ref();
    let next = next.unwrap_or_else(|| panic!("{:?}", p.stalled)).op();
    assert_eq!((&*next.host, &*next.prior), ("demo", OLD));
    running.stop().await.unwrap();
}

/// The operator ends the flight while the agent's pass waits, after its start: the pass
/// has `ended = false`, and ending changes no report revision (hgl-ai#4647). `late`: after
/// the pass's look at the set, and before the incoming slot would start.
async fn ended_while_the_pass_waits(late: bool) {
    let (f, running) = memory().await;
    f.seed().await;
    let p = f.tick().await;
    let flight = p.flight.as_ref().unwrap().id().to_owned();
    let hub = f.hub("deploy");
    let mut local = Fake::new(false);
    let barrier = Some(tokio::sync::Barrier::new(2));
    match late {
        false => local.installed = barrier,
        true => local.handing = barrier,
    }
    let stage = local.installed.as_ref().or(local.handing.as_ref()).unwrap();
    let apply = f.apply(&p, &local);
    tokio::pin!(apply);
    tokio::select! {
        result = &mut apply => panic!("never waited: {result:?}"),
        _ = stage.wait() => {}
    }
    let (mut live, rev) = Plan::load(hub).await.unwrap();
    let taken = live.flight.take().unwrap();
    live.ended.insert("demo".into(), taken);
    live.save(hub, rev).await.unwrap();
    stage.wait().await;
    apply.await.unwrap();
    let calls = local.calls.lock().unwrap().clone();
    // The new version was put back, and never handed over or verified.
    assert_eq!(calls, ["check", "install", "rollback", "health"]);
    let r = unit(&f).await;
    assert_eq!((&r["state"], &r["build"]), (&json!("idle"), &json!(BASE)));
    assert_eq!(
        (&r["failed_builds"], &r["completed"]),
        (&json!([]), &json!(flight))
    );
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_flight_ended_while_the_pass_waits_is_not_handed_over() {
    ended_while_the_pass_waits(false).await;
}

#[tokio::test(start_paused = true)]
async fn a_flight_ended_before_the_incoming_slot_starts_is_not_handed_over() {
    ended_while_the_pass_waits(true).await;
}

#[tokio::test(start_paused = true)]
async fn a_flight_that_can_end_by_itself_is_not_ended() {
    let (f, mut running) = memory().await;
    f.seed_builder().await;
    let p = f.tick().await;
    let flight = p.flight.as_ref().unwrap().id().to_owned();
    let other = end(&f, "e0", "another").await.unwrap_err().to_string();
    assert!(other.contains(&format!("the order for builder on demo is {flight}")));

    let mut local = Fake::new(false);
    local.busy = true;
    f.apply(&p, &local).await.unwrap();
    asked(&f, &mut running, "e1", &flight).await;
    let second = end(&f, "e2", &flight).await.unwrap_err().to_string();
    assert!(second.contains("e1 already asks"), "{second}");
    // Nothing is decided on the report from before the request.
    let p = f.tick().await;
    assert_eq!(p.ends.len(), 1);
    asked_still(&f, &mut running, "e1").await;
    f.apply(&p, &local).await.unwrap();
    f.tick().await;
    let refused = outcome(&f, &mut running, "e1", &flight).await;
    let why = "builder on demo is installing, not broken, and demo reports";
    assert_eq!(refused["refusal"], why);
    local.busy = false;
    f.apply(&p, &local).await.unwrap();
    assert_eq!(unit(&f).await["installed"], MAIN);
    running.stop().await.unwrap();
}

async fn asked_still(f: &Fleet, running: &mut Running, id: &str) {
    let times = running
        .status()
        .deferred
        .iter()
        .filter(|i| *i == id)
        .count();
    advance(f, 31);
    seen(running, id, times + 1).await;
    assert!(record(f, id).await.is_none());
}

#[tokio::test(start_paused = true)]
async fn a_flight_that_ends_first_refuses_the_request() {
    let (f, mut running) = memory().await;
    f.seed_builder().await;
    let p = f.tick().await;
    let flight = p.flight.as_ref().unwrap().id().to_owned();
    asked(&f, &mut running, "e1", &flight).await;
    f.apply(&p, &Fake::new(false)).await.unwrap();
    // Also where the host is gone by then: its order is over.
    advance(&f, 1000);
    f.tick().await;
    let refused = outcome(&f, &mut running, "e1", &flight).await;
    let why = "the order for builder on demo ended by itself";
    assert_eq!(refused["refusal"], why);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_agent_that_never_answers_ends_the_request() {
    let (f, mut running) = memory().await;
    let (_, flight, _) = broken(&f).await;
    asked(&f, &mut running, "e1", &flight).await;
    for hours in [23, 2] {
        assert_eq!(f.tick().await.ends["e1"].reason, None);
        advance(&f, hours * 3600);
        // It reports, but does not look.
        edit(&f, HOST, |v| v["updated_at"] = json!(BOOT)).await;
    }
    f.tick().await;
    let refused = outcome(&f, &mut running, "e1", &flight).await;
    let why = refused["refusal"].as_str().unwrap();
    assert!(why.contains("waited for 24h"), "{why}");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_outage_of_the_service_leaves_no_host_gone() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let p = f.tick().await;
    f.apply(&p, &Fake::new(false)).await.unwrap();
    advance(&f, 3 * 3600);
    let p = f.tick().await;
    assert!(!missing(&p, "demo"));
    // The agent had a round to answer from here on.
    advance(&f, 900);
    assert!(!missing(&f.tick().await, "demo"));
    advance(&f, 1);
    assert!(missing(&f.tick().await, "demo"));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_override_ends_where_only_a_gone_host_is_left() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    f.pin(&["builder"]).await;
    f.tick().await;
    override_builder(&f, MAIN).await.unwrap();
    advance(&f, 901);
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.asks.is_empty());
    let why = &serde_json::to_value(&p).unwrap()["closed"][0]["reason"];
    assert_eq!(why, "demo gets no order until it reports again");
    running.stop().await.unwrap();
}

/// The read of the set before the hand-over fails once: that says nothing of the flight, so
/// no build is marked failed, and the next pass starts the slot (hgl-ai#4658, ruling).
#[tokio::test(start_paused = true)]
async fn a_failed_read_of_the_set_before_the_hand_over_is_looked_at_again() {
    let (f, running) = memory().await;
    f.seed().await;
    let p = f.tick().await;
    let hub = f.hub("deploy");
    let mut local = Fake::new(false);
    local.handing = Some(tokio::sync::Barrier::new(2));
    let original = hub.doc_get("doc.deploy.set").await.unwrap().unwrap().value;
    {
        let stage = local.handing.as_ref().unwrap();
        let apply = f.apply(&p, &local);
        tokio::pin!(apply);
        tokio::select! {
            result = &mut apply => panic!("never reached the hand-over: {result:?}"),
            _ = stage.wait() => {}
        }
        edit(&f, "doc.deploy.set", |v| *v = json!("unreadable")).await;
        stage.wait().await;
        apply.await.unwrap();
    }
    assert_eq!(*local.calls.lock().unwrap(), ["check", "install"]);
    let r = unit(&f).await;
    assert_eq!(r["state"], "installing");
    assert_eq!(r["failed_builds"], json!([]));
    // The set reads again, and the next pass starts the slot.
    edit(&f, "doc.deploy.set", |v| *v = original).await;
    local.handing = None;
    f.apply(&p, &local).await.unwrap();
    let r = unit(&f).await;
    assert_eq!((&r["state"], &r["build"]), (&json!("idle"), &json!(BUILD)));
    assert_eq!(r["failed_builds"], json!([]));
    running.stop().await.unwrap();
}

/// The look at the set has passed, and the start waits in a queue of the helper while the
/// operator ends the flight (hgl-ai#4647). The start carries the end of its authorisation
/// and asks it where it starts, after the wait: nothing starts, no build fails, and the
/// next pass sees the end.
#[tokio::test(start_paused = true)]
async fn a_look_at_the_set_that_went_stale_before_the_slot_starts_is_looked_at_again() {
    let (f, running) = memory().await;
    f.seed().await;
    let p = f.tick().await;
    let flight = p.flight.as_ref().unwrap().id().to_owned();
    let hub = f.hub("deploy");
    let mut local = Fake::new(false);
    local.authorised = Some(tokio::sync::Barrier::new(2));
    {
        let stage = local.authorised.as_ref().unwrap();
        let apply = f.apply(&p, &local);
        tokio::pin!(apply);
        tokio::select! {
            result = &mut apply => panic!("never looked: {result:?}"),
            _ = stage.wait() => {}
        }
        // The flight is ended, and the clock goes past `authorisation_seconds` (30).
        let (mut live, rev) = Plan::load(hub).await.unwrap();
        let taken = live.flight.take().unwrap();
        live.ended.insert("demo".into(), taken);
        live.save(hub, rev).await.unwrap();
        f.memory
            .as_ref()
            .unwrap()
            .1
            .advance(chrono::Duration::seconds(31));
        stage.wait().await;
        apply.await.unwrap();
    }
    assert_eq!(*local.calls.lock().unwrap(), ["check", "install"]);
    let r = unit(&f).await;
    assert_eq!(r["state"], "installing");
    assert_eq!(r["failed_builds"], json!([]));
    assert_eq!(f.report().await["limits"]["authorisation_seconds"], 30);
    // The next pass has the set as it is now.
    local.authorised = None;
    let (live, _) = Plan::load(hub).await.unwrap();
    f.apply(&live, &local).await.unwrap();
    assert_eq!(
        *local.calls.lock().unwrap(),
        ["check", "install", "rollback", "health"]
    );
    let r = unit(&f).await;
    assert_eq!((&r["state"], &r["build"]), (&json!("idle"), &json!(BASE)));
    assert_eq!(
        (&r["failed_builds"], &r["completed"]),
        (&json!([]), &json!(flight))
    );
    running.stop().await.unwrap();
}
