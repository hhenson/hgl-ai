//! A unit is taken out of the agent's settings, and comes back.
use super::*;

const OTHER: &str = "3333333333333333333333333333333333333333";
const OTHER_BUILD: &str = "20261218-162000-333333";

fn image(version: &str, build: &str) -> Image {
    Image {
        version: version.into(),
        build: build.into(),
    }
}

/// The agent starts with these units, each with its helper.
async fn start(f: &Fleet, units: &[(&str, &Fake)]) -> Result<Value> {
    let h = f.hub("deploy");
    let doc = h.doc_get(HOST).await?.unwrap();
    let mut host: Host = serde_json::from_value(doc.value)?;
    let units = units.iter();
    let units = units.map(|(unit, fake)| (*unit, (false, *fake as &dyn Helper)));
    let (p, _) = Plan::load(h).await?;
    host.take_units(&units.collect(), &f.opts.host, &p).await?;
    h.doc_update(HOST, json!(host), doc.revision).await?;
    Ok(f.report().await)
}

fn holds(helper: &Fake, installed: Image, previous: Option<Image>) {
    *helper.image.lock().unwrap() = Inspection::Complete {
        installed,
        previous,
    };
}

#[tokio::test(start_paused = true)]
async fn a_unit_that_was_out_comes_back_with_another_version_and_rolls() {
    let (f, running) = memory().await;
    inputs::land(&f, FIRST, OTHER, "builder").await;
    f.seed().await;
    let (builder, deploy) = (Fake::new(false), Fake::new(false));
    let first = f.tick().await;
    f.apply(&first, &builder).await.unwrap();
    let before = f.report().await["units"]["builder"].clone();
    assert_eq!(
        (&before["installed"], &before["prior"]),
        (&json!(MAIN), &json!(OLD))
    );

    // Out, once the service has read how the order ended.
    let out = start(&f, &[("deploy", &deploy)]).await.unwrap();
    assert_eq!(out["units"]["builder"], before);
    f.pin(&["deploy"]).await;
    assert!(f.tick().await.flight.is_none());
    f.pin(&[]).await;

    // What it did stays, and what it had goes.
    let h = f.hub("deploy");
    let mut doc = h.doc_get(HOST).await.unwrap().unwrap();
    doc.value["units"]["builder"]["failed"] = json!({OTHER: "health"});
    doc.value["units"]["builder"]["failed_builds"] = json!([BASE]);
    doc.value["units"]["builder"]["without"] = json!(["slow"]);
    doc.value["units"]["builder"]["prior_without"] = json!(["slow"]);
    h.doc_update(HOST, doc.value, doc.revision).await.unwrap();
    let out = start(&f, &[("deploy", &deploy)]).await.unwrap()["units"]["builder"].clone();
    for gone in ["installed", "prior", "build", "prior_build", "without"] {
        assert!(out[gone].is_null(), "{gone}: {}", out[gone]);
    }
    assert_eq!(out["prior_without"], json!([]));
    assert_eq!(out["failed"], json!({OTHER: "health"}));
    assert_eq!(out["failed_builds"], json!([BASE]));
    assert_eq!(out["journal"], before["journal"]);

    // The other unit rolls meanwhile, with an order above those of the one that is out.
    let p = f.tick().await;
    let flight = p
        .flight
        .as_ref()
        .unwrap_or_else(|| panic!("{:?}", p.blocked));
    assert_eq!(flight.op().unit, "deploy");
    f.apply(&p, &deploy).await.unwrap();
    let p = f.tick().await;
    assert!(p.flight.is_none(), "no order for a unit that is out");

    f.record("builder", OTHER, OTHER_BUILD, FIRST).await;
    // Another version was installed by hand. The agent reads it, and the unit rolls.
    let dir = f.dir.path().join(OTHER).join("builder");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        f.dir.path().join(OLD).join("builder/unit.toml"),
        dir.join("unit.toml"),
    )
    .unwrap();
    holds(
        &builder,
        image(OTHER, OTHER_BUILD),
        Some(image(MAIN, BUILD)),
    );
    let both = [("builder", &builder), ("deploy", &deploy)];
    let back = start(&f, &both).await.unwrap()["units"]["builder"].clone();
    assert_eq!(
        (&back["installed"], &back["build"]),
        (&json!(OTHER), &json!(OTHER_BUILD))
    );
    assert_eq!(
        (&back["prior"], &back["prior_build"]),
        (&json!(MAIN), &json!(BUILD))
    );
    let p = f.tick().await;
    let flight = p
        .flight
        .as_ref()
        .unwrap_or_else(|| panic!("{:?}", p.blocked));
    assert_eq!(
        (&*flight.op().unit, &*flight.op().prior),
        ("builder", OTHER)
    );
    f.apply(&p, &builder).await.unwrap();
    let rolled = f.report().await["units"]["builder"].clone();
    assert_eq!(
        (&rolled["state"], &rolled["installed"]),
        (&json!("idle"), &json!(MAIN))
    );
    running.stop().await.unwrap();
}

/// The unit is out on one host. It goes back on the other.
#[tokio::test(start_paused = true)]
async fn a_unit_that_is_out_on_one_host_can_be_rolled_back_on_the_others() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let p = f.tick().await;
    f.apply(&p, &Fake::new(false)).await.unwrap();
    f.tick().await;
    let h = f.hub("deploy");
    let mut other = f.report().await;
    let out = other["units"]["builder"].as_object_mut().unwrap();
    for gone in ["installed", "prior", "build", "prior_build"] {
        out.remove(gone);
    }
    // Before and after the host that has it.
    for name in ["a-host", "other"] {
        let name = format!("doc.deploy.host.{name}");
        h.doc_create(&name, other.clone()).await.unwrap();
    }
    let mut set = h.doc_get(SET).await.unwrap().unwrap();
    set.value["landed"]["builder"][OLD] = json!(["linux-x86_64"]);
    h.doc_update(SET, set.value, set.revision).await.unwrap();
    let args = ["deploy", "rollback", "builder"].map(String::from);
    hgl_ai_deploy::command(h, &args).await.unwrap();
    let (p, _) = Plan::load(h).await.unwrap();
    let asked: Vec<_> = p.asks.values().collect();
    assert_eq!(asked.len(), 1);
    assert_eq!((&*asked[0].unit, &*asked[0].version), ("builder", OLD));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_unit_with_an_order_under_way_keeps_its_record() {
    let (f, running) = memory().await;
    f.seed().await;
    let h = f.hub("deploy");
    let saved = h.doc_get(HOST).await.unwrap().unwrap().value;
    let cases = [
        ("state", json!("verifying")),
        ("state", json!("broken")),
        ("pending", json!("an-order")),
    ];
    for (key, value) in cases {
        let mut report = saved.clone();
        report["units"]["builder"][key] = value;
        let doc = h.doc_get(HOST).await.unwrap().unwrap();
        h.doc_update(HOST, report.clone(), doc.revision)
            .await
            .unwrap();
        let out = start(&f, &[("deploy", &Fake::new(false))]).await.unwrap();
        assert_eq!(out["units"]["builder"], report["units"]["builder"]);
    }
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn another_version_under_a_unit_that_stayed_is_an_error() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let builder = Fake::new(false);
    holds(&builder, image(OTHER, OTHER_BUILD), None);
    let report = start(&f, &[("builder", &builder)]).await.unwrap();
    assert_eq!(report["units"]["builder"]["installed"], OLD);
    f.apply(&f.tick().await, &builder).await.unwrap();
    let unit = f.report().await["units"]["builder"].clone();
    assert_eq!(unit["state"], "broken");
    assert_eq!(unit["reason"], "unknown or ambiguous installed transaction");
    running.stop().await.unwrap();
}

/// The agent stops at such an order, so an operator can end it.
#[tokio::test(start_paused = true)]
async fn an_order_that_the_agent_never_took_can_be_ended_once_the_unit_is_out() {
    let (f, mut running) = memory().await;
    f.seed_builder().await;
    let flight = f.tick().await.flight.unwrap().id().to_owned();
    let out = start(&f, &[]).await.unwrap();
    assert_eq!(out["units"]["builder"]["installed"], Value::Null);
    let agent = f.tick().await;
    let mut store = Store::load(f.hub("deploy"), "demo").await.unwrap();
    let turn = store.turn(&agent, &f.opts, &f.schemas, |_| None).await;
    assert!(turn.unwrap_err().to_string().contains("unknown unit"));
    ends::asked(&f, &mut running, "e1", &flight).await;
    let p = f.tick().await;
    assert!(p.flight.is_none() && p.ended.is_empty());
    let record = ends::outcome(&f, &mut running, "e1", &flight).await;
    assert_eq!(record["refusal"], Value::Null);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_agent_without_a_broken_unit_stops_until_the_unit_is_back() {
    let (f, mut running) = memory().await;
    let (p, flight, local) = ends::broken(&f).await;
    let before = f.report().await["units"]["builder"].clone();
    let out = start(&f, &[]).await.unwrap();
    assert_eq!(out["units"]["builder"], before);
    let mut store = Store::load(f.hub("deploy"), "demo").await.unwrap();
    let stopped = store.turn(&p, &f.opts, &f.schemas, |_| None).await;
    let why = stopped.unwrap_err().to_string();
    assert!(
        why.contains("unknown unit builder") && why.contains(&flight),
        "{why}"
    );

    // Back in the settings and repaired, its order can be ended.
    start(&f, &[("builder", &local)]).await.unwrap();
    ends::put(&local, false);
    ends::asked(&f, &mut running, "e1", &flight).await;
    let p = f.tick().await;
    let ((), _) = tokio::join!(
        async { f.apply(&p, &local).await.unwrap() },
        f.answer("rules", "req.rules.set", json!({"changed":1}))
    );
    let ended = f.report().await["units"]["builder"].clone();
    assert_eq!(
        (&ended["state"], &ended["installed"]),
        (&json!("idle"), &json!(OLD))
    );
    running.stop().await.unwrap();
}

/// The order of a unit has ended, and the agent starts without that unit before the
/// service reads the outcome. It waits for that, and then forgets the version.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_agent_without_the_unit_leaves_the_outcome_to_the_service_first() {
    let (f, running) = memory().await;
    f.seed_builder().await;
    let p = f.tick().await;
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let mut opts = f.opts();
    opts.agent = Some(hgl_ai_deploy::local::Config {
        platform: "linux-x86_64".into(),
        units: Default::default(),
        observed: Default::default(),
        reboot: "disabled".into(),
        lock: f.dir.path().join("agent.lock"),
    });
    let mut reports = f.hub("deploy").doc_watch(HOST).await.unwrap();
    // The report as it is, before the agent starts.
    reports.next().await.unwrap().unwrap();
    let boot = BOOT.to_owned().into();
    let story = async {
        let first = reports.next().await.unwrap().unwrap().value;
        assert_eq!(first["units"]["builder"]["installed"], MAIN);
        let p = f.tick().await;
        assert!(p.flight.is_none() && p.blocked.is_none(), "{:?}", p.blocked);
        while f.report().await["units"]["builder"]["installed"] != Value::Null {
            reports.next().await.unwrap().unwrap();
        }
    };
    tokio::select! {
        ended = hgl_ai_deploy::serve(f.clients["deploy"].clone(), &opts, &boot) =>
            panic!("the agent ended: {ended:?}"),
        () = story => {}
    }
    running.stop().await.unwrap();
}
