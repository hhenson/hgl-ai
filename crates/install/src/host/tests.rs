use super::*;
use crate::{Os, Output, sys::fake::Fake};
use agent::Daemon;
use hgl_ai_proto::host::{HostKeys, Operation, Order};
use nkeys::KeyPair;

const OLD: &str = "2026.12.9";
const NEW: &str = "2026.12.10";

#[test]
fn host_report_only_includes_a_known_running_commit() {
    let sha = "0123456789abcdef0123456789abcdef01234567";
    let started_at = "19700101T000000Z";
    let updated_at = "19700101T000030Z";
    for commit in [None, Some(sha)] {
        let body = report_body(
            None,
            &Journal::default(),
            None,
            commit,
            started_at,
            updated_at,
        );
        assert_eq!(body["started_at"], started_at);
        assert_eq!(body["updated_at"], updated_at);
        assert_eq!(body["running_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(
            body.get("running_commit"),
            commit.map(serde_json::Value::from).as_ref()
        );
    }
}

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
        bridge: Some(daemon(OLD, 11)),
        builder: Some(daemon(OLD, 22)),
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
    .sign("alpha", key)
    .unwrap();
    serde_json::from_slice(&serde_json::to_vec(&order).unwrap()).unwrap()
}

fn install() -> Operation {
    Operation::Install {
        version: NEW.into(),
        prior: OLD.into(),
    }
}

fn restart(pid: u32, sent_at: i64) -> Operation {
    Operation::Restart {
        service: Service::Builder,
        pid,
        sent_at,
        reason: "end drain".into(),
    }
}

fn take(
    j: &mut Journal,
    order: SignedOrder,
    keys: &HostKeys,
    status: &Status,
    now: i64,
) -> Option<Action> {
    let route = order.order.subject("alpha");
    j.accept(order, "alpha", &route, keys, status, now)
}

#[test]
fn reboot_resumes_drain_and_restart_can_end_it_without_repeating_install() {
    let (installer, operator, keys) = keys();
    let root = tempfile::tempdir().unwrap();
    let sys = Fake::new(root.path(), Os::Linux);
    sys.on(|cmd| {
        Output::success(if cmd.args.contains(&"restart".into()) {
            "SIGTERM 33"
        } else {
            ""
        })
    });
    let store = Store {
        sys: &sys,
        path: &root.path().join("journal"),
    };
    let mut j = store.load().unwrap();
    let mut s = initial();
    let action = take(&mut j, signed("i", install(), &installer), &keys, &s, 0).unwrap();
    store.apply(&mut j, action).unwrap();
    s.installed = NEW.into();
    s.previous = Some(OLD.into());
    s.bridge = Some(daemon(NEW, 15));
    let mut j = store.load().unwrap();
    assert_eq!(j.observe(&s, 5000), None);
    assert!(!j.idle());
    assert!(j.results["i"].state.contains("builder draining"));
    let order = signed("r", restart(22, 4400), &operator);
    let action = take(&mut j, order.clone(), &keys, &s, 5000).unwrap();
    store.apply(&mut j, action).unwrap();
    let mut j = store.load().unwrap();
    assert_eq!(take(&mut j, order, &keys, &s, 5000), None);
    assert!(j.results["r"].repeated);
    assert!(!j.idle());
    s.builder = Some(daemon(NEW, 33));
    assert_eq!(j.observe(&s, 5001), None);
    assert!(j.idle());
    assert_eq!(j.results["i"].state, "running");
    assert_eq!(
        j.results["i"].signer,
        Some(format!("install/{}", installer.public_key()))
    );
    assert_eq!(
        j.results["r"].signer,
        Some(format!("restart/{}", operator.public_key()))
    );
    assert_eq!(j.results["r"].stopped_work, ["job"]);
    assert_eq!(j.results["r"].replacement.as_ref().unwrap().pid, 33);
    assert_eq!(j.results["r"].signal.as_deref(), Some("SIGTERM"));
    assert_eq!(
        sys.runs(),
        [
            "/usr/bin/sudo -n -- /usr/local/libexec/hgl-ai-host-helper install 2026.12.10",
            "/usr/bin/sudo -n -- /usr/local/libexec/hgl-ai-host-helper restart builder 22",
        ]
    );
}

#[test]
fn unready_start_survives_reboot_and_rolls_back_once_while_other_daemon_drains() {
    let (installer, _, keys) = keys();
    let mut j = Journal::default();
    let mut s = initial();
    let action = take(&mut j, signed("i", install(), &installer), &keys, &s, 0).unwrap();
    j.called(&action, Ok(String::new()));
    s.installed = NEW.into();
    s.bridge = Some(Daemon {
        ready: false,
        ..daemon(NEW, 33)
    });
    assert_eq!(j.observe(&s, 10), None);
    let mut j: Journal = serde_json::from_slice(&serde_json::to_vec(&j).unwrap()).unwrap();
    s.bridge = None;
    let rollback = j.observe(&s, 150).unwrap();
    assert_eq!(rollback, Action::Rollback(NEW.into()));
    j.called(&rollback, Ok(String::new()));
    s.installed = OLD.into();
    assert_eq!(j.observe(&s, 151), None);
    assert_eq!(j.results["i"].state, "rolled back after readiness failure");
    assert!(j.idle());
}

#[test]
fn failed_replacement_survives_reboot_then_releases_the_next_order() {
    let (installer, operator, keys) = keys();
    for interrupted in [false, true] {
        let mut j = Journal::default();
        let mut s = initial();
        let order = signed("r", restart(22, 1000), &operator);
        let action = take(&mut j, order, &keys, &s, 1000).unwrap();
        if interrupted {
            // Crash between recording intent and recording the helper's receipt.
            s.builder = None;
        } else {
            j.called(&action, Ok("SIGTERM".into()));
            s.builder = Some(Daemon {
                ready: false,
                ..daemon(OLD, 33)
            });
        }
        assert_eq!(j.observe(&s, 1010), None);
        assert!(!j.idle());
        j.dirty.clear();
        let mut j: Journal = serde_json::from_slice(&serde_json::to_vec(&j).unwrap()).unwrap();
        assert_eq!(j.observe(&s, 1200), None);
        assert_eq!(j.results["r"].state, "replacement readiness failed");
        assert!(j.idle() && j.dirty.contains("r"));
        assert_eq!(
            take(
                &mut j,
                signed("next", install(), &installer),
                &keys,
                &s,
                1201
            ),
            Some(Action::Install(NEW.into()))
        );
    }
}

#[test]
fn absence_counts_even_without_a_start_report_but_drain_resets_the_wait() {
    let (installer, _, keys) = keys();
    for initially_ready in [false, true] {
        let mut j = Journal::default();
        let mut s = initial();
        let action = take(&mut j, signed("i", install(), &installer), &keys, &s, 0).unwrap();
        j.called(&action, Ok(String::new()));
        s.installed = NEW.into();
        if initially_ready {
            s.bridge = Some(daemon(NEW, 35));
            assert_eq!(j.observe(&s, 5), None);
        }
        s.bridge = None;
        assert_eq!(j.observe(&s, 10), None);
        assert!(j.results["i"].state.contains("bridge absent"));
        if !initially_ready {
            s.bridge = initial().bridge;
            assert_eq!(j.observe(&s, 20), None);
            assert_eq!(j.observe(&s, 1000), None);
            assert!(j.results["i"].state.contains("bridge draining"));
            s.bridge = None;
            assert_eq!(j.observe(&s, 1010), None);
        }
        let mut j: Journal = serde_json::from_slice(&serde_json::to_vec(&j).unwrap()).unwrap();
        assert_eq!(j.observe(&s, 1300), Some(Action::Rollback(NEW.into())));
    }
}

#[test]
fn explicit_rollback_fails_if_the_daemon_never_appears() {
    let (installer, _, keys) = keys();
    let mut j = Journal::default();
    let mut s = initial();
    s.installed = NEW.into();
    s.previous = Some(OLD.into());
    let op = Operation::Rollback {
        version: NEW.into(),
        prior: NEW.into(),
    };
    let action = take(&mut j, signed("undo", op, &installer), &keys, &s, 0).unwrap();
    j.called(&action, Ok(String::new()));
    s.installed = OLD.into();
    s.builder = None;
    assert_eq!(j.observe(&s, 10), None);
    assert_eq!(j.observe(&s, 200), None);
    assert_eq!(j.results["undo"].state, "rollback readiness failed");
    assert!(j.idle());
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
    let mut tampered = signed("changed", restart(22, 1000), &operator);
    tampered.order.operation = restart(22, 999);
    for order in [
        bad,
        unsigned,
        tampered,
        signed("wrong-key", install(), &KeyPair::new_user()),
        signed("installer", restart(22, 1000), &installer),
        signed("operator", install(), &operator),
        signed("old", restart(22, 399), &operator),
        signed("future", restart(22, 1001), &operator),
        signed("pid", restart(11, 1000), &operator),
        signed(
            "prior",
            Operation::Install {
                version: NEW.into(),
                prior: "1.2.3".into(),
            },
            &installer,
        ),
        signed(
            "invalid",
            Operation::Install {
                version: "-v".into(),
                prior: OLD.into(),
            },
            &installer,
        ),
        signed(
            "older",
            Operation::Install {
                version: "1.0.0".into(),
                prior: OLD.into(),
            },
            &installer,
        ),
        signed(
            "wrong-rollback",
            Operation::Rollback {
                version: NEW.into(),
                prior: OLD.into(),
            },
            &installer,
        ),
    ] {
        let id = order.order.id.clone();
        assert_eq!(take(&mut j, order, &keys, &s, 1000), None, "{id}");
        assert!(j.dirty.contains(&id) && j.idle());
    }
    let order = signed("route", restart(22, 1000), &operator);
    assert!(order.verify("beta", &subject("beta", true), &keys).is_err());
    assert!(
        order
            .verify("alpha", &subject("alpha", false), &keys)
            .is_err()
    );
}

#[test]
fn refusals_do_not_reserve_ids_or_mark_authenticated_orders_repeated() {
    let (installer, operator, keys) = keys();
    let s = initial();
    let mut bad = signed("install", restart(22, 1000), &operator);
    bad.order.operation = restart(22, 999);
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
    let restart = signed("restart", restart(22, 1000), &operator);
    assert_eq!(
        take(&mut j, install.clone(), &keys, &s, 1000),
        Some(Action::Install(NEW.into()))
    );
    assert_eq!(
        take(&mut j, restart, &keys, &s, 1000),
        Some(Action::Restart(Service::Builder, 22))
    );
    assert!(j.dirty.contains("install") && j.dirty.contains("restart"));
    j.dirty.clear();
    assert_eq!(take(&mut j, bad, &keys, &s, 1000), None);
    j.malformed(br#"{"id":"restart"}"#);
    assert!(j.dirty.is_empty());
    for id in ["install", "restart"] {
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
    let rollback = Operation::Rollback {
        version: OLD.into(),
        prior: OLD.into(),
    };
    for (key, expected) in [
        (&installer, [true, true, false]),
        (&operator, [false, false, true]),
        (&unrelated, [false; 3]),
        (&shared, [false; 3]),
    ] {
        for (op, allowed) in [install(), rollback.clone(), restart(22, 1000)]
            .into_iter()
            .zip(expected)
        {
            let order = signed("test", op, key);
            assert_eq!(
                order
                    .verify("alpha", &order.order.subject("alpha"), &keys)
                    .is_ok(),
                allowed,
                "{:?}",
                order.order.operation
            );
        }
    }
}

#[test]
fn rollback_names_the_install_being_undone_and_serializes_changes() {
    let (installer, _, keys) = keys();
    let mut j = Journal::default();
    let mut s = initial();
    s.installed = NEW.into();
    s.previous = Some(OLD.into());
    let rollback = Operation::Rollback {
        version: NEW.into(),
        prior: NEW.into(),
    };
    assert_eq!(
        take(
            &mut j,
            signed("first", rollback.clone(), &installer),
            &keys,
            &s,
            1
        ),
        Some(Action::Rollback(NEW.into()))
    );
    assert_eq!(
        take(&mut j, signed("next", rollback, &installer), &keys, &s, 2),
        None
    );
    s.installed = OLD.into();
    assert_eq!(j.observe(&s, 3), None);
    assert!(j.idle());
}
