//! An override of a unit on several hosts goes on after an interruption.
use super::*;

const OTHER: &str = "doc.deploy.host.other";

// The builder runs on two hosts, and an override of it is queued.
async fn queued() -> (Fleet, hgl_ai_kit::Running) {
    let (f, running) = memory().await;
    f.seed().await;
    f.pin(&["builder", "deploy"]).await;
    let mut host = f.report().await;
    host["units"].as_object_mut().unwrap().remove("deploy");
    f.hub("deploy").doc_create(OTHER, host).await.unwrap();
    f.tick().await;
    override_builder(&f, MAIN).await.unwrap();
    (f, running)
}

async fn order(f: &Fleet, host: &str) -> Plan {
    let p = f.tick().await;
    let flight = p.flight.as_ref().expect("an order");
    assert!(flight.force.is_some());
    assert_eq!(flight.op().host, host);
    p
}

async fn install(f: &mut Fleet, host: &str) {
    let p = order(f, host).await;
    f.opts.host = host.into();
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let doc = format!("doc.deploy.host.{host}");
    let doc = f.hub("deploy").doc_get(&doc).await.unwrap().unwrap();
    assert_eq!(doc.value["units"]["builder"]["build"], BUILD);
}

// The agent stops in `Checking`, and its next start finds the old image.
pub(super) async fn stop_in_checking(f: &Fleet, p: &Plan) {
    let mut local = Fake::new(false);
    local.stage = Some(tokio::sync::Barrier::new(2));
    tokio::select! {
        _ = local.stage.as_ref().unwrap().wait() => {}
        r = f.apply(p, &local) => panic!("not interrupted: {r:?}"),
    }
    let state = &f.report().await["units"]["builder"]["state"];
    assert_eq!(*state, "checking");
    f.apply(p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["builder"]["build"], BASE);
}

#[tokio::test(start_paused = true)]
async fn a_restart_in_checking_does_not_end_an_override_on_two_hosts() {
    let (mut f, running) = queued().await;
    let first = order(&f, "demo").await;
    stop_in_checking(&f, &first).await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.asks.len() == 1);
    assert_eq!(p.blocked.as_deref(), Some("interrupted ticket"));
    install(&mut f, "demo").await;
    install(&mut f, "other").await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.asks.is_empty());
    running.stop().await.unwrap();
}

/// Nor does one in the middle of the install.
#[tokio::test(start_paused = true)]
async fn a_restart_within_the_install_does_not_end_an_override() {
    let (mut f, running) = queued().await;
    let p = order(&f, "demo").await;
    let mut local = Fake::new(false);
    local.stop = Some(tokio::sync::Notify::new());
    tokio::select! {
        () = local.stop.as_ref().unwrap().notified() => {}
        r = f.apply(&p, &local) => panic!("not interrupted: {r:?}"),
    }
    let (candidate, prior) = pair();
    *local.image.lock().unwrap() = Inspection::Incomplete { candidate, prior };
    f.apply(&p, &local).await.unwrap();
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.asks.len() == 1);
    install(&mut f, "demo").await;
    install(&mut f, "other").await;
    assert!(f.tick().await.asks.is_empty());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_read_that_fails_once_does_not_end_an_override() {
    let (mut f, running) = queued().await;
    let path = f.dir.path().join(MAIN).join("builder/unit.toml");
    let text = std::fs::read(&path).unwrap();
    let p = order(&f, "demo").await;
    let mut local = Fake::new(false);
    local.remove_manifest = Some(path.clone());
    f.apply(&p, &local).await.unwrap();
    assert_eq!(*local.calls.lock().unwrap(), ["check"]);
    std::fs::write(&path, text).unwrap();
    assert_eq!(f.tick().await.asks.len(), 1);
    install(&mut f, "demo").await;
    install(&mut f, "other").await;
    assert!(f.tick().await.asks.is_empty());
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_roll_back_or_a_refused_proof_ends_an_override() {
    for replaced in [false, true] {
        let (f, running) = queued().await;
        let p = order(&f, "demo").await;
        let mut local = Fake::new(true);
        if replaced {
            local.replace = Some((
                f.clients["builder"].clone(),
                format!("doc.builder.build.{BUILD}"),
            ));
            f.apply(&p, &local).await.unwrap();
        } else {
            f.pin(&["deploy"]).await;
            let ((), _) = tokio::join!(
                async { f.apply(&p, &local).await.unwrap() },
                f.answer("rules", "req.rules.set", json!({"changed":1}))
            );
        }
        let p = f.tick().await;
        assert!(p.flight.is_none() && p.asks.is_empty(), "{replaced}");
        let other = f.hub("deploy").doc_get(OTHER).await.unwrap().unwrap();
        assert_eq!(other.value["units"]["builder"]["build"], BASE);
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn an_override_that_is_always_interrupted_ends() {
    let (f, running) = queued().await;
    let text = "[deploy]\nhost = 'demo'\nlimits = { interruptions = 3 }\n";
    std::fs::write(f.dir.path().join("host.toml"), text).unwrap();
    for left in (0..3).rev() {
        let p = order(&f, "demo").await;
        stop_in_checking(&f, &p).await;
        let p = f.tick().await;
        assert_eq!(p.asks.is_empty(), left == 0);
        assert_eq!(p.closed.len(), usize::from(left == 0));
    }
    running.stop().await.unwrap();
}
