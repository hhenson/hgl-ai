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
