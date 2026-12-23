//! Deploy rolls itself: what the agent notes before it installs its own program, and
//! what becomes of the order when it is cut off. The service that puts a version back is
//! hgl-ai#4069's. `back` does what it does, by the same literal path and content.
use super::*;

const STAMP: &str = "2222222222222222222222222222222222222222.20261218-161010-aaaaaa\n";

fn path(f: &Fleet) -> PathBuf {
    f.dir.path().join("agent.lock.rolling")
}
fn noted(f: &Fleet) -> Option<String> {
    std::fs::read_to_string(path(f)).ok()
}
fn agent(f: &Fleet) -> hgl_ai_deploy::local::Config {
    hgl_ai_deploy::local::Config {
        platform: "linux-x86_64".into(),
        units: Default::default(),
        reboot: "disabled".into(),
        lock: f.dir.path().join("agent.lock"),
    }
}

/// An order for deploy itself, and the helper of an agent that will be replaced.
async fn own() -> (Fleet, hgl_ai_kit::Running, Plan, Fake) {
    let (mut f, running) = memory().await;
    f.opts.agent = Some(agent(&f));
    f.seed().await;
    f.pin(&["builder"]).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().unit, "deploy");
    let mut local = Fake::new(false);
    local.replaced = true;
    (f, running, p, local)
}

/// systemd starts this when the agent has failed. True if it put a version back.
fn back(f: &Fleet, local: &Fake) -> bool {
    let mut image = local.image.lock().unwrap();
    let Inspection::Complete {
        installed,
        previous,
    } = &*image
    else {
        unreachable!()
    };
    if noted(f) != Some(format!("{}\n", installed.stamp())) {
        return false;
    }
    *image = Inspection::Complete {
        installed: previous.clone().unwrap(),
        previous: Some(installed.clone()),
    };
    true
}

async fn unit(f: &Fleet) -> Value {
    f.report().await["units"]["deploy"].clone()
}

#[tokio::test(start_paused = true)]
async fn the_order_stays_open_until_the_new_agent_runs() {
    let (f, running, p, mut local) = own().await;
    for _ in 0..2 {
        f.apply(&p, &local).await.unwrap();
        assert_eq!(unit(&f).await["state"], "verifying");
        assert_eq!(noted(&f).as_deref(), Some(STAMP));
    }
    // The agent ends without a fault, and its successor goes on.
    local.replaced = false;
    f.apply(&p, &local).await.unwrap();
    let rolled = unit(&f).await;
    assert_eq!(
        (&rolled["state"], &rolled["installed"]),
        (&json!("idle"), &json!(MAIN))
    );
    assert_eq!(rolled["failed"], json!({}));
    assert!(noted(&f).is_none());
    // A later crash puts nothing back.
    assert!(!back(&f, &local));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn cut_off_after_the_marker_nothing_is_put_back() {
    let (f, running, p, mut local) = own().await;
    local.stop = Some(tokio::sync::Notify::new());
    tokio::select! {
        _ = f.apply(&p, &local) => panic!("the install ended"),
        () = local.stop.as_ref().unwrap().notified() => {}
    }
    assert_eq!(noted(&f).as_deref(), Some(STAMP));
    assert!(!back(&f, &local), "the version before is still there");
    f.apply(&p, &local).await.unwrap();
    let ended = unit(&f).await;
    assert_eq!(
        (&ended["state"], &ended["installed"]),
        (&json!("idle"), &json!(OLD))
    );
    assert_eq!(ended["reason"], "interrupted ticket");
    assert_eq!(ended["failed"], json!({}));
    assert!(noted(&f).is_none());
    running.stop().await.unwrap();
}

/// Cut off before the report says so. The order can be given again.
#[tokio::test(start_paused = true)]
async fn cut_off_after_the_install_the_version_did_not_fail() {
    for crashed in [false, true] {
        let (f, running, p, mut local) = own().await;
        f.apply(&p, &local).await.unwrap();
        let h = f.hub("deploy");
        let mut doc = h.doc_get(HOST).await.unwrap().unwrap();
        doc.value["units"]["deploy"]["state"] = json!("installing");
        doc.value["units"]["deploy"]["installed"] = json!(OLD);
        doc.value["units"]["deploy"]["build"] = json!(BASE);
        h.doc_update(HOST, doc.value, doc.revision).await.unwrap();
        if crashed {
            assert!(back(&f, &local));
        }
        local.replaced = false;
        f.apply(&p, &local).await.unwrap();
        let ended = unit(&f).await;
        let version = if crashed { OLD } else { MAIN };
        assert_eq!(
            (&ended["state"], &ended["installed"]),
            (&json!("idle"), &json!(version))
        );
        assert_eq!(ended["failed"], json!({}));
        assert!(noted(&f).is_none());
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_agent_that_does_not_start_is_a_failed_roll_with_its_pin() {
    let (f, running, p, mut local) = own().await;
    f.apply(&p, &local).await.unwrap();
    assert!(back(&f, &local));
    assert!(!back(&f, &local), "once");
    // The old program starts again.
    local.replaced = false;
    let ((), pin) = tokio::join!(
        async { f.apply(&p, &local).await.unwrap() },
        f.answer("rules", "req.rules.set", json!({"changed":1}))
    );
    assert_eq!(pin.body["key"], "pins.deploy");
    assert_eq!(pin.body["value"]["version"], OLD);
    assert_eq!(pin.body["value"]["reason"], "the new agent did not start");
    let failed = unit(&f).await;
    assert_eq!(
        (&failed["state"], &failed["installed"]),
        (&json!("idle"), &json!(OLD))
    );
    assert_eq!(failed["failed"][MAIN], "the new agent did not start");
    assert_eq!(failed["failed_builds"], json!([DEPLOY_BUILD]));
    assert!(noted(&f).is_none());
    // The helper was not asked to roll back a second time.
    assert!(!local.calls.lock().unwrap().contains(&"rollback"));
    assert!(f.tick().await.flight.is_none());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_agent_that_never_ends_for_the_new_one_rolls_back() {
    let (f, running, p, local) = own().await;
    f.apply(&p, &local).await.unwrap();
    f.memory
        .as_ref()
        .unwrap()
        .1
        .advance(chrono::Duration::seconds(300));
    let ((), pin) = tokio::join!(
        async { f.apply(&p, &local).await.unwrap() },
        f.answer("rules", "req.rules.set", json!({"changed":1}))
    );
    assert_eq!(pin.body["value"]["reason"], "the new agent did not start");
    assert_eq!(unit(&f).await["installed"], OLD);
    assert!(local.calls.lock().unwrap().contains(&"rollback"));
    assert!(noted(&f).is_none());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_broken_roll_keeps_its_way_back_until_the_order_is_ended() {
    let (f, mut running, p, mut local) = own().await;
    let flight = p.flight.as_ref().unwrap().id().to_owned();
    // The new program fails its check, and the helper cannot roll back.
    (local.fail, local.broken) = (true, true);
    f.apply(&p, &local).await.unwrap();
    assert_eq!(unit(&f).await["state"], "broken");
    assert_eq!(noted(&f).as_deref(), Some(STAMP));
    // The old agent ends for the new program, which does not start.
    assert!(back(&f, &local));
    assert!(!back(&f, &local), "once");
    f.apply(&p, &local).await.unwrap();
    assert_eq!(unit(&f).await["state"], "broken");

    ends::asked(&f, &mut running, "e1", &flight).await;
    let p = f.tick().await;
    // While the marker cannot go, the request has no answer.
    std::fs::remove_file(path(&f)).unwrap();
    std::fs::create_dir(path(&f)).unwrap();
    f.apply(&p, &local).await.unwrap();
    let open = unit(&f).await;
    assert_eq!(
        (&open["state"], &open["repair"]),
        (&json!("broken"), &Value::Null)
    );
    std::fs::remove_dir(path(&f)).unwrap();
    std::fs::write(path(&f), STAMP).unwrap();
    let ((), _) = tokio::join!(
        async { f.apply(&p, &local).await.unwrap() },
        f.answer("rules", "req.rules.set", json!({"changed":1}))
    );
    let ended = unit(&f).await;
    assert_eq!(
        (&ended["state"], &ended["installed"]),
        (&json!("idle"), &json!(OLD))
    );
    assert_eq!(ended["failed_builds"], json!([DEPLOY_BUILD]));
    assert!(noted(&f).is_none());
    running.stop().await.unwrap();
}

/// A report that says the roll is over, with the marker there: the next crash would
/// put the version before back under it.
#[tokio::test(start_paused = true)]
async fn the_order_is_not_over_while_the_marker_cannot_go() {
    let (f, running, p, mut local) = own().await;
    f.apply(&p, &local).await.unwrap();
    local.replaced = false;
    // An unlink fails on a directory.
    std::fs::remove_file(path(&f)).unwrap();
    std::fs::create_dir(path(&f)).unwrap();
    for _ in 0..2 {
        f.apply(&p, &local).await.unwrap();
        let open = unit(&f).await;
        assert_eq!(
            (&open["state"], &open["pending"]),
            (&json!("verifying"), &Value::Null)
        );
        assert_ne!(open["completed"], json!(p.flight.as_ref().unwrap().id()));
    }
    std::fs::remove_dir(path(&f)).unwrap();
    f.apply(&p, &local).await.unwrap();
    let over = unit(&f).await;
    assert_eq!(
        (&over["state"], &over["installed"]),
        (&json!("idle"), &json!(MAIN))
    );
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn without_a_marker_nothing_is_installed() {
    let (mut f, running, p, local) = own().await;
    f.opts.agent.as_mut().unwrap().lock = f.dir.path().join("none/agent.lock");
    f.apply(&p, &local).await.unwrap();
    assert_eq!(*local.calls.lock().unwrap(), ["check"]);
    let ended = unit(&f).await;
    assert_eq!(
        (&ended["state"], &ended["installed"]),
        (&json!("idle"), &json!(OLD))
    );
    let why = ended["reason"].as_str().unwrap();
    assert!(why.starts_with("cannot note the roll: "), "{why}");
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn another_unit_has_no_marker_and_does_not_wait() {
    let (mut f, running) = memory().await;
    f.opts.agent = Some(agent(&f));
    f.seed_builder().await;
    let mut local = Fake::new(false);
    local.replaced = true;
    local.stop = Some(tokio::sync::Notify::new());
    let p = f.tick().await;
    tokio::select! {
        _ = f.apply(&p, &local) => panic!("the install ended"),
        () = local.stop.as_ref().unwrap().notified() => {}
    }
    assert!(noted(&f).is_none());
    local.stop = None;
    f.apply(&p, &local).await.unwrap();
    assert!(f.tick().await.flight.is_none());
    f.apply(&f.tick().await, &local).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["installed"], MAIN);
    running.stop().await.unwrap();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_agent_that_starts_keeps_the_marker_of_its_own_order_alone() {
    for (state, kept) in [("idle", false), ("broken", true), ("verifying", true)] {
        let (f, running, _, _) = own().await;
        let h = f.hub("deploy");
        let mut doc = h.doc_get(HOST).await.unwrap().unwrap();
        doc.value["units"]["deploy"]["state"] = json!(state);
        h.doc_update(HOST, doc.value, doc.revision).await.unwrap();
        std::fs::write(path(&f), STAMP).unwrap();
        let mut reports = h.doc_watch(HOST).await.unwrap();
        reports.next().await.unwrap().unwrap();
        let boot = BOOT.to_owned().into();
        // It has looked by its first report. Then it stops at the order, as its settings
        // have no unit.
        let ended = hgl_ai_deploy::serve(f.clients["deploy"].clone(), &f.opts, &boot).await;
        let why = ended.unwrap_err().to_string();
        assert!(why.starts_with("unknown unit deploy"), "{why}");
        reports.next().await.unwrap().unwrap();
        assert_eq!(noted(&f).is_some(), kept, "{state}");
        running.stop().await.unwrap();
    }
}
