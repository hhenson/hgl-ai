//! A roll starts from what its version consumes, and looks at what is installed.
use super::*;

const NEED: &str = "evt.roles.done.v2";
const OLDER: &str = "4444444444444444444444444444444444444444";

fn declare(f: &Fleet, rows: &[(&str, &str, &str)]) {
    for (version, unit, field) in rows {
        let path = f.dir.path().join(version).join(unit).join("unit.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, format!("{text}{field} = ['{NEED}']\n")).unwrap();
    }
}

async fn set(f: &Fleet) -> Value {
    let d = f.hub("deploy").doc_get(SET).await.unwrap().unwrap();
    f.check("doc.deploy.set.v1", &d.value);
    d.value
}

async fn change(f: &Fleet, change: impl FnOnce(&mut Value)) {
    let h = f.hub("deploy");
    let mut d = h.doc_get(HOST).await.unwrap().unwrap();
    change(&mut d.value);
    h.doc_update(HOST, d.value, d.revision).await.unwrap();
}

// The wanted deploy withdraws the contract that the new builder consumes. A
// pin keeps deploy where it is.
async fn downgrade() -> (Fleet, hgl_ai_kit::Running) {
    let (f, running) = memory().await;
    f.seed().await;
    declare(
        &f,
        &[(MAIN, "builder", "consumes"), (OLD, "deploy", "provides")],
    );
    f.pin(&["deploy"]).await;
    (f, running)
}

fn held(p: &Plan, why: &str) {
    assert!(
        p.flight.is_none(),
        "{:?}",
        p.flight.as_ref().map(|f| f.op())
    );
    let reason = &p.stalled["builder"];
    assert!(reason.contains(why), "{reason}");
}

#[tokio::test(start_paused = true)]
async fn a_downgrade_of_the_provider_on_one_host_holds_its_consumer() {
    let (f, running) = downgrade().await;
    // An older version than the contract, and not the wanted one either.
    let dir = f.dir.path().join(OLDER).join("deploy");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        f.dir.path().join(MAIN).join("deploy/unit.toml"),
        dir.join("unit.toml"),
    )
    .unwrap();
    let mut other = f.report().await;
    other["units"].as_object_mut().unwrap().remove("builder");
    other["units"]["deploy"]["installed"] = json!(OLDER);
    f.hub("deploy")
        .doc_create("doc.deploy.host.other", other)
        .await
        .unwrap();
    let p = f.tick().await;
    assert_eq!(p.wanted["deploy"], MAIN);
    held(&p, &format!("deploy does not yet provide {NEED}"));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_contract_whose_last_provider_is_gone_holds_its_consumer() {
    let (f, running) = downgrade().await;
    change(&f, |host| {
        host["units"]["deploy"]["prior"] = json!(OLD);
        host["units"]["deploy"]["installed"] = json!(MAIN);
        host["units"]["deploy"]["build"] = json!(DEPLOY_BUILD);
    })
    .await;
    held(&f.tick().await, &format!("missing provider for {NEED}"));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_installed_provider_serves_until_its_own_downgrade_is_held() {
    let (f, running) = downgrade().await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().unit, "builder");
    f.apply(&p, &Fake::new(false)).await.unwrap();
    f.pin(&[]).await;
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert!(p.stalled["deploy"].contains("builder still consumes"));
    running.stop().await.unwrap();
}

// Two providers may each do a part, so the other one does not stand in.
#[tokio::test(start_paused = true)]
async fn a_withdrawn_contract_waits_for_its_consumer_beside_another_provider() {
    let (f, running) = memory().await;
    f.seed().await;
    declare(
        &f,
        &[
            (OLD, "builder", "provides"),
            (OLD, "deploy", "provides"),
            (MAIN, "deploy", "provides"),
        ],
    );
    for (version, consumes) in [(OLD, NEED), (MAIN, "health.v1")] {
        let dir = f.dir.path().join(version).join("tester");
        std::fs::create_dir_all(&dir).unwrap();
        let text = "name = 'tester'\njob = 'demo'\nplatforms = ['linux-x86_64']\n";
        let text = format!("{text}consumes = ['{consumes}']\n");
        std::fs::write(dir.join("unit.toml"), text).unwrap();
    }
    f.pin(&["deploy"]).await;
    // The consumer is installed, then only kept for a roll-back, then gone.
    for (installed, prior) in [(OLD, None), (MAIN, Some(OLD)), (MAIN, Some(MAIN))] {
        change(&f, |host| {
            let mut tester = host["units"]["deploy"].clone();
            tester["installed"] = json!(installed);
            tester["prior"] = json!(prior);
            host["units"]["tester"] = tester;
        })
        .await;
        let p = f.tick().await;
        if installed == OLD || prior == Some(OLD) {
            held(&p, &format!("tester still consumes {NEED}"));
        } else {
            assert_eq!(p.flight.unwrap().op().unit, "builder");
        }
    }
    running.stop().await.unwrap();
}

// A reader can land before its provider. A contract that only the unit itself
// provided has no other provider either.
#[tokio::test(start_paused = true)]
async fn a_contract_that_no_other_unit_provides_is_named_and_holds_nothing() {
    for own in [false, true] {
        let (f, running) = memory().await;
        f.seed().await;
        declare(&f, &[(MAIN, "builder", "consumes")]);
        if own {
            declare(&f, &[(OLD, "builder", "provides")]);
        }
        f.pin(&["deploy"]).await;
        let p = f.tick().await;
        assert_eq!(p.flight.as_ref().unwrap().op().unit, "builder");
        let named = json!({"builder":{"version":MAIN,"contracts":[NEED]}});
        assert_eq!(set(&f).await["unprovided"], named);
        // It stays for the whole roll, and goes with it.
        assert!(f.tick().await.flight.is_some());
        assert_eq!(set(&f).await["unprovided"], named);
        f.apply(&p, &Fake::new(false)).await.unwrap();
        f.tick().await;
        assert!(set(&f).await["unprovided"].is_null());
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_shared_contract_is_neither_missing_nor_named() {
    let (f, running) = memory().await;
    f.seed().await;
    let path = f.dir.path().join(MAIN).join("builder/unit.toml");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(path, format!("{text}consumes = ['health.v1', 'up.v1']\n")).unwrap();
    f.pin(&["deploy"]).await;
    assert_eq!(f.tick().await.flight.unwrap().op().unit, "builder");
    assert!(set(&f).await["unprovided"].is_null());
    running.stop().await.unwrap();
}

// The entry is about the roll under way. A host that cannot take one has none.
#[tokio::test(start_paused = true)]
async fn a_host_that_is_not_idle_names_no_contract() {
    let (f, running) = memory().await;
    f.seed().await;
    declare(&f, &[(MAIN, "builder", "consumes")]);
    f.pin(&["deploy"]).await;
    change(&f, |host| host["blocked"] = json!("no space")).await;
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert!(p.blocked.unwrap().contains("not idle"));
    assert!(set(&f).await["unprovided"].is_null());
    change(&f, |host| {
        host.as_object_mut().unwrap().remove("blocked");
    })
    .await;
    assert!(f.tick().await.flight.is_some());
    assert_eq!(
        set(&f).await["unprovided"]["builder"]["contracts"],
        json!([NEED])
    );
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_failed_roll_takes_its_contracts_with_it() {
    let (f, running) = memory().await;
    f.seed().await;
    declare(&f, &[(MAIN, "builder", "consumes")]);
    f.pin(&["deploy"]).await;
    let p = f.tick().await;
    assert!(set(&f).await["unprovided"]["builder"].is_object());
    let failing = Fake::new(true);
    let ((), pin) = tokio::join!(
        async { f.apply(&p, &failing).await.unwrap() },
        f.answer("rules", "req.rules.set", json!({"changed":1}))
    );
    assert_eq!(pin.body["key"], "pins.builder");
    let p = f.tick().await;
    assert!(p.flight.is_none());
    assert!(p.blocked.is_some());
    assert!(set(&f).await["unprovided"].is_null());
    running.stop().await.unwrap();
}

/// The install broke with nobody able to say which version is there, the host went, and
/// the operator ended the flight. Another unit rolls on another host, unless a version
/// that can be there still consumes what the roll takes away.
#[tokio::test(start_paused = true)]
async fn a_broken_unit_of_unknown_version_holds_no_other_unit_once_its_flight_ended() {
    // The order goes from OLD to MAIN, and OLDER was kept beside OLD.
    for consumer in [None, Some(MAIN), Some(OLD), Some(OLDER)] {
        let (f, mut running) = memory().await;
        f.seed().await;
        let dir = f.dir.path().join(OLDER).join("builder");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(
            f.dir.path().join(OLD).join("builder/unit.toml"),
            dir.join("unit.toml"),
        )
        .unwrap();
        change(&f, |host| {
            host["units"]["builder"]["prior"] = json!(OLDER);
        })
        .await;
        match consumer {
            None => declare(&f, &[(MAIN, "deploy", "consumes")]),
            Some(version) => declare(
                &f,
                &[
                    (version, "builder", "consumes"),
                    (OLD, "deploy", "provides"),
                ],
            ),
        }
        let mut other = f.report().await;
        other["units"].as_object_mut().unwrap().remove("builder");
        f.hub("deploy")
            .doc_create("doc.deploy.host.other", other)
            .await
            .unwrap();
        let p = f.tick().await;
        let flight = p.flight.as_ref().unwrap();
        assert_eq!(
            (&*flight.op().unit, &*flight.op().host),
            ("builder", "demo")
        );
        let flight = flight.id().to_owned();
        let local = Fake::new(false);
        // The helper never says how the install ended.
        *local.unavailable.lock().unwrap() = (usize::MAX, false);
        f.apply(&p, &local).await.unwrap();
        let broken = f.report().await["units"]["builder"].clone();
        assert_eq!(
            (&broken["state"], &broken["installed"]),
            (&json!("broken"), &Value::Null)
        );
        assert_eq!(broken["prior"], OLDER);
        ends::demo_goes(&f).await;
        ends::asked(&f, &mut running, "e1", &flight).await;
        let p = f.tick().await;
        assert_eq!(p.ended["demo"].id(), flight);
        if consumer.is_some() {
            assert!(p.flight.is_none());
            let why = &p.stalled["deploy"];
            assert!(why.contains("builder still consumes"), "{why}");
        } else {
            let next = p.flight.as_ref();
            let next = next.unwrap_or_else(|| panic!("{:?}", p.stalled)).op();
            assert_eq!((&*next.unit, &*next.host), ("deploy", "other"));
        }
        running.stop().await.unwrap();
    }
}

/// `bridge` is installed and its new version consumes what the landed `roles` provides.
/// That one is proven too, so it would get an order on each host that rolls it.
async fn beside_roles() -> (Fleet, hgl_ai_kit::Running) {
    let (f, running) = memory().await;
    f.seed_platforms("bridge", None, &["linux-x86_64"], false)
        .await;
    for version in [OLD, MAIN] {
        let dir = f.dir.path().join(version).join("roles");
        std::fs::create_dir_all(&dir).unwrap();
        let text = "name = 'roles'\njob = 'demo'\nplatforms = ['linux-x86_64']\n";
        std::fs::write(dir.join("unit.toml"), text).unwrap();
    }
    declare(&f, &[(MAIN, "bridge", "consumes")]);
    // The landing copies this manifest.
    declare(&f, &[(MAIN, "roles", "provides")]);
    inputs::land(&f, FIRST, OLD, "roles").await;
    landings::land(&f, &["roles"]).await;
    let next = landings::NEXT;
    let mut b = landings::build(&f, BUILD, landings::NEW_BUILD, next, next).await;
    b["unit"] = json!("roles");
    b["asked"]["event"]["body"]["unit"] = json!("roles");
    f.result(b.clone()).await;
    landings::verdict(&f, landings::NEW_RUN, &b).await;
    (f, running)
}

fn seen(version: &str) -> Value {
    json!({"roles": {"version": version, "where": "program hgl-ai-roles"}})
}

fn stalled(p: &Plan, why: &str) {
    assert!(p.flight.is_none());
    let reason = p.stalled.get("bridge");
    assert!(reason.is_some_and(|r| r.contains(why)), "{:?}", p.stalled);
}

#[tokio::test(start_paused = true)]
async fn an_observed_provider_counts_as_installed_and_gets_no_order() {
    let (f, running) = beside_roles().await;
    let p = f.tick().await;
    assert_eq!(p.wanted["roles"], landings::NEXT);
    stalled(&p, &format!("missing provider for {NEED}"));

    // An older one holds the bridge, and is not brought up to date.
    change(&f, |host| host["observed"] = seen(OLD)).await;
    let older = format!("roles does not yet provide {NEED}");
    stalled(&f.tick().await, &older);
    stalled(&f.tick().await, &older);

    // Another hand installs the new one.
    change(&f, |host| host["observed"] = seen(landings::NEXT)).await;
    let p = f.tick().await;
    let flight = p.flight.as_ref();
    let flight = flight.unwrap_or_else(|| panic!("{:?}", p.stalled)).op();
    assert_eq!((&*flight.unit, &*flight.version), ("bridge", MAIN));
    assert!(p.unprovided.is_empty());
    f.apply(&p, &Fake::new(false)).await.unwrap();
    // The agent's own save keeps what it observed.
    let report = f.report().await;
    assert_eq!(report["units"]["bridge"]["installed"], MAIN);
    assert_eq!(report["observed"], seen(landings::NEXT));

    // Nor does an old one get an order once nothing else is to be rolled.
    change(&f, |host| host["observed"] = seen(OLD)).await;
    assert!(f.tick().await.flight.is_none());
    // The same version in `units` does.
    let build = "20261218-160000-444444";
    f.record("roles", OLD, build, FIRST).await;
    change(&f, |host| {
        host.as_object_mut().unwrap().remove("observed");
        let mut roles = host["units"]["bridge"].clone();
        roles["installed"] = json!(OLD);
        roles["build"] = json!(build);
        host["units"]["roles"] = roles;
    })
    .await;
    let p = f.tick().await;
    let flight = p.flight.as_ref();
    let flight = flight.unwrap_or_else(|| panic!("{:?}", p.stalled)).op();
    assert_eq!((&*flight.unit, &*flight.prior), ("roles", OLD));
    running.stop().await.unwrap();
}

/// The agents of two hosts see different versions of it.
#[tokio::test(start_paused = true)]
async fn an_observed_provider_must_be_ready_on_each_host() {
    let (f, running) = beside_roles().await;
    let mut other = f.report().await;
    other["units"] = json!({});
    other["observed"] = seen(OLD);
    change(&f, |host| host["observed"] = seen(landings::NEXT)).await;
    let h = f.hub("deploy");
    h.doc_create("doc.deploy.host.other", other).await.unwrap();
    let older = format!("roles does not yet provide {NEED}");
    stalled(&f.tick().await, &older);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_withdrawn_contract_waits_for_its_observed_consumer() {
    let (f, running) = memory().await;
    f.seed_platforms("bridge", None, &["linux-x86_64"], false)
        .await;
    declare(&f, &[(OLD, "bridge", "provides")]);
    for (version, consumes) in [(OLD, NEED), (MAIN, "health.v1")] {
        let dir = f.dir.path().join(version).join("roles");
        std::fs::create_dir_all(&dir).unwrap();
        let text = "name = 'roles'\njob = 'demo'\nplatforms = ['linux-x86_64']\n";
        let text = format!("{text}consumes = ['{consumes}']\n");
        std::fs::write(dir.join("unit.toml"), text).unwrap();
    }
    change(&f, |host| host["observed"] = seen(OLD)).await;
    stalled(&f.tick().await, &format!("roles still consumes {NEED}"));
    change(&f, |host| host["observed"] = seen(MAIN)).await;
    assert_eq!(f.tick().await.flight.unwrap().op().unit, "bridge");
    running.stop().await.unwrap();
}

/// A unit that was taken out of the settings keeps a record. Only one that says nothing of
/// a version gives way to what the agent observes.
#[tokio::test(start_paused = true)]
async fn a_record_that_still_counts_goes_before_what_is_observed() {
    let bare = json!({"installed": null, "last_round": BOOT, "state": "idle",
        "failed": {}, "seconds": {}, "since_us": 0});
    for (key, value) in [
        ("state", json!("idle")),
        ("build", json!(BASE)),
        ("pending", json!("an-order")),
        ("state", json!("broken")),
    ] {
        let (f, running) = beside_roles().await;
        let mut record = bare.clone();
        record[key] = value;
        // On a host of its own, as an open order there would hold the others by itself.
        let mut other = f.report().await;
        other["units"] = json!({"roles": record});
        other["observed"] = seen(landings::NEXT);
        let h = f.hub("deploy");
        h.doc_create("doc.deploy.host.other", other).await.unwrap();
        let p = f.tick().await;
        if record == bare {
            assert_eq!(p.flight.unwrap().op().unit, "bridge");
        } else {
            assert!(p.flight.is_none(), "{record}");
            let why = &p.stalled["bridge"];
            assert!(why.contains("unknown installed version"), "{why}");
        }
        running.stop().await.unwrap();
    }
}
