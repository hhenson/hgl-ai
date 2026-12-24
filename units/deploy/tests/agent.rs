use hgl_ai_deploy::{
    agent::{Action, Daemon, Journal, Status},
    proto::{HostKeys, Operation, Order, SignedOrder},
};
use nkeys::KeyPair;
const OLD: &str = "1111111111111111111111111111111111111111";
const NEW: &str = "2222222222222222222222222222222222222222";
fn daemon(version: &str, pid: u32) -> Daemon {
    Daemon {
        running_version: version.into(),
        pid,
        started_at: "19700101T000000Z".into(),
        ready: true,
        work: vec!["job".into()],
    }
}

fn initial() -> Status {
    Status {
        installed: OLD.into(),
        previous: None,
        daemon: Some(daemon(OLD, 11)),
    }
}

fn keys() -> (KeyPair, KeyPair, HostKeys) {
    let installer = KeyPair::new_user();
    let operator = KeyPair::new_user();
    let keys = HostKeys {
        install: vec![installer.public_key()],
        restart: vec![operator.public_key()],
    };
    (installer, operator, keys)
}

fn signed(id: &str, operation: Operation, key: &KeyPair) -> SignedOrder {
    let order = Order {
        id: id.into(),
        operation,
    }
    .sign(key)
    .unwrap();
    serde_json::from_slice(&serde_json::to_vec(&order).unwrap()).unwrap()
}

fn install() -> Operation {
    Operation {
        unit: "bridge".into(),
        host: "alpha".into(),
        build: "20261218-161000-2b3c4d".into(),
        version: NEW.into(),
        prior: OLD.into(),
    }
}

fn take(
    j: &mut Journal,
    order: SignedOrder,
    keys: &HostKeys,
    s: &Status,
    _now: i64,
) -> Option<Action> {
    j.accept(order, "alpha", keys, s)
}
#[test]
fn reboot_resumes_drain_and_restart_can_end_it_without_repeating_install() {
    let (installer, _, keys) = keys();
    let mut j = Journal::default();
    let mut s = initial();
    let order = signed("i", install(), &installer);
    assert_eq!(
        take(&mut j, order.clone(), &keys, &s, 0),
        Some(Action::Install(NEW.into()))
    );
    s.installed = NEW.into();
    s.previous = Some(OLD.into());
    let mut j: Journal = serde_json::from_slice(&serde_json::to_vec(&j).unwrap()).unwrap();
    assert_eq!(j.observe(&s, 5000, 120), None);
    assert!(!j.idle());
    assert!(j.results["i"].state.contains("draining"));
    assert_eq!(take(&mut j, order, &keys, &s, 5000), None);
    assert!(j.results["i"].repeated);
    s.daemon = Some(daemon(NEW, 33));
    assert_eq!(j.observe(&s, 5001, 120), None);
    assert!(j.idle());
    assert_eq!(j.results["i"].state, "running");
    assert_eq!(
        j.results["i"].signer,
        Some(format!("install/{}", installer.public_key()))
    );
}
#[test]
fn unready_start_survives_reboot_and_rolls_back_once_while_other_daemon_drains() {
    let (installer, _, keys) = keys();
    let mut j = Journal::default();
    let mut s = initial();
    let _action = take(&mut j, signed("i", install(), &installer), &keys, &s, 0).unwrap();

    s.installed = NEW.into();
    s.daemon = Some(Daemon {
        ready: false,
        ..daemon(NEW, 33)
    });
    assert_eq!(j.observe(&s, 10, 120), None);
    let mut j: Journal = serde_json::from_slice(&serde_json::to_vec(&j).unwrap()).unwrap();
    s.daemon = None;
    let rollback = j.observe(&s, 150, 120).unwrap();
    assert_eq!(rollback, Action::Rollback(NEW.into()));

    s.installed = OLD.into();
    assert_eq!(j.observe(&s, 151, 120), None);
    assert_eq!(j.results["i"].state, "rolled back after readiness failure");
    assert!(j.idle());
}

#[test]
fn absence_counts_even_without_a_start_report_but_drain_resets_the_wait() {
    let (installer, _, keys) = keys();
    for initially_ready in [false, true] {
        let mut j = Journal::default();
        let mut s = initial();
        let _action = take(&mut j, signed("i", install(), &installer), &keys, &s, 0).unwrap();

        s.installed = NEW.into();
        if initially_ready {
            s.daemon = Some(Daemon {
                ready: false,
                started_at: "19700101T000005Z".into(),
                ..daemon(NEW, 35)
            });
            assert_eq!(j.observe(&s, 5, 120), None);
        }
        s.daemon = None;
        assert_eq!(j.observe(&s, 10, 120), None);
        assert!(j.results["i"].state.contains("bridge absent"));
        if !initially_ready {
            s.daemon = initial().daemon;
            assert_eq!(j.observe(&s, 20, 120), None);
            assert_eq!(j.observe(&s, 1000, 120), None);
            assert!(j.results["i"].state.contains("bridge draining"));
            s.daemon = None;
            assert_eq!(j.observe(&s, 1010, 120), None);
        }
        let mut j: Journal = serde_json::from_slice(&serde_json::to_vec(&j).unwrap()).unwrap();
        assert_eq!(j.observe(&s, 1300, 120), Some(Action::Rollback(NEW.into())));
    }
}

#[test]
fn refused_orders_have_results_and_no_helper_action() {
    let (installer, operator, keys) = keys();
    let mut j = Journal::default();
    let s = initial();
    let mut bad = signed("bad", install(), &installer);
    bad.signature = "abcd".into();
    let mut unsigned = signed("missing", install(), &installer);
    unsigned.signature.clear();
    let mut tampered = signed("changed", install(), &installer);
    tampered.order.operation.build = "20261218-161000-aaaaaa".into();
    for order in [
        bad,
        unsigned,
        tampered,
        signed("wrong-key", install(), &KeyPair::new_user()),
        signed("operator", install(), &operator),
        signed(
            "prior",
            Operation {
                version: NEW.into(),
                prior: "1.2.3".into(),
                ..install()
            },
            &installer,
        ),
        signed(
            "invalid",
            Operation {
                version: "-v".into(),
                prior: OLD.into(),
                ..install()
            },
            &installer,
        ),
        signed(
            "older",
            Operation {
                version: "1.0.0".into(),
                prior: OLD.into(),
                ..install()
            },
            &installer,
        ),
    ] {
        let id = order.order.id.clone();
        assert_eq!(take(&mut j, order, &keys, &s, 1000), None, "{id}");
        assert!(j.dirty.contains(&id) && j.idle());
    }

    let order = signed("route", install(), &installer);
    assert!(order.verify("beta", &keys).is_err());
}
#[test]
fn refusals_do_not_reserve_ids_or_mark_authenticated_orders_repeated() {
    let (installer, _, keys) = keys();
    let s = initial();
    let mut bad = signed("install", install(), &installer);
    bad.order.operation.unit = "builder".into();
    let mut j = Journal::default();
    assert_eq!(take(&mut j, bad.clone(), &keys, &s, 1000), None);
    j.malformed(br#"{"order":{"id":"restart"}}"#);
    assert!(j.dirty.contains("install") && j.dirty.contains("restart"));
    j.dirty.clear();

    let mut j: Journal = serde_json::from_slice(&serde_json::to_vec(&j).unwrap()).unwrap();
    assert!(j.results.is_empty());
    assert_eq!(j.report("install").state, "bad signature");
    assert_eq!(j.report("restart").state, "malformed or unsigned order");
    let install = signed("install", install(), &installer);
    assert_eq!(
        take(&mut j, install.clone(), &keys, &s, 1000),
        Some(Action::Install(NEW.into()))
    );
    j.dirty.clear();
    assert_eq!(take(&mut j, bad, &keys, &s, 1000), None);

    assert!(j.dirty.is_empty());
    {
        let id = "install";
        assert_eq!(j.report(id).state, "applying");
        assert!(!j.report(id).repeated);
    }
    assert_eq!(take(&mut j, install, &keys, &s, 1000), None);
    assert!(j.results["install"].repeated);
}

#[test]
fn unsigned_results_in_an_older_journal_do_not_consume_ids() {
    let (installer, _, keys) = keys();
    let mut j = Journal::default();
    j.malformed(br#"{"id":"old"}"#);
    let mut old = serde_json::to_value(&j).unwrap();
    old["results"] = old.as_object_mut().unwrap().remove("refusals").unwrap();
    old["results"]["old"]["repeated"] = true.into();
    let mut restored: Journal = serde_json::from_value(old).unwrap();
    let order = signed("old", install(), &installer);
    assert_eq!(
        take(&mut restored, order, &keys, &initial(), 1000),
        Some(Action::Install(NEW.into()))
    );
    assert!(!restored.report("old").repeated);
}

#[test]
fn signing_lists_are_disjoint_and_named_by_verb() {
    let (installer, operator, mut keys) = keys();
    let wire = serde_json::json!({
        "install": [installer.public_key()],
        "restart": [operator.public_key()],
    });
    assert_eq!(serde_json::from_value::<HostKeys>(wire).unwrap(), keys);
    assert!(serde_json::from_value::<HostKeys>(serde_json::json!({"unknown": []})).is_err());
    let unrelated = KeyPair::new_user();
    let shared = KeyPair::new_user();
    keys.restart.push(shared.public_key());
    keys.install.push(shared.public_key());

    for (key, expected) in [
        (&installer, true),
        (&operator, false),
        (&shared, false),
        (&unrelated, false),
    ] {
        assert_eq!(
            signed("order", install(), key)
                .verify("alpha", &keys)
                .is_ok(),
            expected
        );
    }
}
#[test]
fn rollback_names_the_install_being_undone_and_serializes_changes() {
    let (installer, _, keys) = keys();
    let mut j = Journal::default();
    let mut s = initial();
    let undo = Operation {
        prior: NEW.into(),
        version: OLD.into(),
        ..install()
    };
    assert!(
        take(
            &mut j,
            signed("wrong", undo.clone(), &installer),
            &keys,
            &s,
            0
        )
        .is_none()
    );
    s.installed = NEW.into();
    assert!(
        take(
            &mut j,
            signed("rollback", undo.clone(), &installer),
            &keys,
            &s,
            0
        )
        .is_some()
    );
    assert!(take(&mut j, signed("second", undo, &installer), &keys, &s, 0).is_none());
    assert_eq!(j.results["second"].state, "change in progress");
}
