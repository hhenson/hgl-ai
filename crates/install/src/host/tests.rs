use super::*;
use crate::{Os, Output, sys::fake::Fake};
use agent::Daemon;
use hgl_ai_proto::host::{HostKeys, Operation, Order};
use nkeys::KeyPair;

const OLD: &str = "2026.12.9";
const NEW: &str = "2026.12.10";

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
    let controller = KeyPair::new_user();
    let coord = KeyPair::new_user();
    let keys = HostKeys {
        controller: vec![controller.public_key()],
        coord: vec![coord.public_key()],
    };
    (controller, coord, keys)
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
fn reboot_resumes_drain_and_coord_can_end_it_without_repeating_install() {
    let (controller, coord, keys) = keys();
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
    let action = take(&mut j, signed("i", install(), &controller), &keys, &s, 0).unwrap();
    store.apply(&mut j, action).unwrap();
    s.installed = NEW.into();
    s.previous = Some(OLD.into());
    s.bridge = Some(daemon(NEW, 15));
    let mut j = store.load().unwrap();
    assert_eq!(j.observe(&s, 5000), None);
    assert!(!j.idle());
    assert!(j.results["i"].state.contains("builder draining"));
    let order = signed("r", restart(22, 4400), &coord);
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
    let (controller, _, keys) = keys();
    let mut j = Journal::default();
    let mut s = initial();
    let action = take(&mut j, signed("i", install(), &controller), &keys, &s, 0).unwrap();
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
fn refused_orders_have_results_and_no_helper_action() {
    let (controller, coord, keys) = keys();
    let mut j = Journal::default();
    let s = initial();
    let mut bad = signed("bad", install(), &controller);
    bad.signature = "abcd".into();
    let mut unsigned = signed("missing", install(), &controller);
    unsigned.signature.clear();
    let mut tampered = signed("changed", restart(22, 1000), &coord);
    tampered.order.operation = restart(22, 999);
    for order in [
        bad,
        unsigned,
        tampered,
        signed("wrong-key", install(), &KeyPair::new_user()),
        signed("controller", restart(22, 1000), &controller),
        signed("old", restart(22, 399), &coord),
        signed("future", restart(22, 1001), &coord),
        signed("pid", restart(11, 1000), &coord),
        signed(
            "prior",
            Operation::Install {
                version: NEW.into(),
                prior: "1.2.3".into(),
            },
            &coord,
        ),
        signed(
            "invalid",
            Operation::Install {
                version: "-v".into(),
                prior: OLD.into(),
            },
            &coord,
        ),
        signed(
            "older",
            Operation::Install {
                version: "1.0.0".into(),
                prior: OLD.into(),
            },
            &coord,
        ),
        signed(
            "wrong-rollback",
            Operation::Rollback {
                version: NEW.into(),
                prior: OLD.into(),
            },
            &coord,
        ),
    ] {
        let id = order.order.id.clone();
        assert_eq!(take(&mut j, order, &keys, &s, 1000), None, "{id}");
        assert!(j.dirty.contains(&id) && j.idle());
    }
    let order = signed("route", restart(22, 1000), &coord);
    assert!(order.verify("beta", &subject("beta", true), &keys).is_err());
    assert!(
        order
            .verify("alpha", &subject("alpha", false), &keys)
            .is_err()
    );
}

#[test]
fn rollback_names_the_install_being_undone_and_serializes_changes() {
    let (controller, _, keys) = keys();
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
            signed("first", rollback.clone(), &controller),
            &keys,
            &s,
            1
        ),
        Some(Action::Rollback(NEW.into()))
    );
    assert_eq!(
        take(&mut j, signed("next", rollback, &controller), &keys, &s, 2),
        None
    );
    s.installed = OLD.into();
    assert_eq!(j.observe(&s, 3), None);
    assert!(j.idle());
}
