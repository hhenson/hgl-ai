//! The hub has the rights of a version before that is ordered (hgl-ai#4088).
use super::*;
use hgl_ai_deploy::{limits::Limits, rights::Left};

// Also the version that `limits::land_next` lands.
const KEPT: &str = "3333333333333333333333333333333333333333";
const OTHER: &str = "doc.deploy.host.other";

/// Keeps each request, and says what it was told to. `Err`: it fails with that.
struct Played {
    asked: Mutex<Vec<Value>>,
    says: Mutex<Result<Vec<Left>, &'static str>>,
    // It has the files of no version.
    blind: Mutex<bool>,
}
impl Played {
    fn says(&self, says: Result<Vec<Left>, &'static str>) {
        *self.says.lock().unwrap() = says;
    }
    fn asked(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}
#[async_trait::async_trait]
impl Installer for Played {
    async fn give(&self, request: &Value, limits: &Limits) -> Result<Given> {
        self.asked.lock().unwrap().push(request.clone());
        let says = self.says.lock().unwrap().clone();
        let mut given = Generous.give(request, limits).await?;
        given.left_out = says.map_err(anyhow::Error::msg)?;
        if *self.blind.lock().unwrap() {
            given.read.clear();
        }
        Ok(given)
    }
}

fn left(version: &str, of: &str, by_apply: bool) -> Left {
    Left {
        unit: "builder".into(),
        version: version.into(),
        of: of.into(),
        right: "writing note.>".into(),
        by_apply,
    }
}

/// The command in deploy status for a unit that waits for its rights.
fn past() -> String {
    format!("hgl-ai deploy override roll builder@{MAIN} --reason TEXT")
}

async fn fleet() -> (Fleet, hgl_ai_kit::Running, Arc<Played>) {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    running.stop().await.unwrap();
    let hub = Arc::new(Played {
        asked: Mutex::default(),
        says: Mutex::new(Ok(vec![])),
        blind: Mutex::default(),
    });
    let running = Deploy::new(f.opts(), key.keypair())
        .unwrap()
        .with_installer(hub.clone())
        .start(
            f.clients["deploy"].clone(),
            parse_stamp(BOOT).unwrap(),
            None,
        )
        .await
        .unwrap();
    f.seed_builder().await;
    (f, running, hub)
}

#[tokio::test(start_paused = true)]
async fn the_hub_is_given_every_version_in_use_before_each_order() {
    let (mut f, running, hub) = fleet().await;
    let text = json!({"contracts/builder/hub.toml":"unit = 'builder'\n",
        "units/builder/unit.toml":files::manifest()});
    files::record(&f, BUILD, text.clone()).await;
    let staged = f.opts.manifests.join(MAIN).join("builder/unit.toml");
    std::fs::write(staged, files::manifest()).unwrap();
    // Another host still keeps a version that nobody has the files of.
    let mut other = f.report().await;
    other["units"]["builder"]["prior"] = json!(KEPT);
    f.hub("deploy").doc_create(OTHER, other).await.unwrap();

    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().host, "demo");
    let request = json!({
        "in_use": {"builder": [OLD, MAIN, KEPT]},
        "files": {"builder": {MAIN: text}},
    });
    assert_eq!(*hub.asked.lock().unwrap(), std::slice::from_ref(&request));
    f.apply(&p, &Fake::new(false)).await.unwrap();
    // No answer is kept: a right can have gone since.
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().host, "other");
    f.opts.host = "other".into();
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert!(f.tick().await.flight.is_none());
    assert_eq!(*hub.asked.lock().unwrap(), [request.clone(), request]);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_unit_waits_only_for_a_right_of_its_own_that_the_version_needs() {
    let (f, running, hub) = fleet().await;
    for (by_apply, way) in [
        (true, "run install apply: writing note.>"),
        (false, "an installer that knows them: writing note.>"),
    ] {
        hub.says(Ok(vec![left(MAIN, "builder", by_apply)]));
        let p = f.tick().await;
        assert!(p.flight.is_none());
        assert!(p.stalled["builder"].contains(way), "{:?}", p.stalled);
        assert_eq!(p.ways["builder"], past());
    }
    // The operator's, the hub's own, and one of the version that this one replaces.
    hub.says(Ok(vec![
        left(MAIN, "operator", true),
        left(MAIN, "hub", false),
        left(OLD, "builder", true),
    ]));
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().version, MAIN);
    assert_eq!(hub.asked(), 3);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_installer_that_fails_is_asked_again_at_the_next_tick() {
    let (f, running, hub) = fleet().await;
    hub.says(Err("another installer owns the hub"));
    let p = f.tick().await;
    assert!(p.flight.is_none());
    let why = &p.stalled["builder"];
    assert!(why.contains("another installer owns the hub"), "{why}");
    hub.says(Ok(vec![]));
    let p = f.tick().await;
    assert!(p.flight.is_some(), "{:?}", p.blocked);
    assert_eq!(hub.asked(), 2);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_override_asks_for_the_rights_and_does_not_wait() {
    let (f, running, hub) = fleet().await;
    f.pin(&["builder"]).await;
    // A roll that is not due changes nothing on the hub.
    assert!(f.tick().await.flight.is_none());
    assert_eq!(hub.asked(), 0);
    hub.says(Err("the hub is busy"));
    override_builder(&f, MAIN).await.unwrap();
    let p = f.tick().await;
    assert!(p.flight.as_ref().unwrap().force.is_some());
    assert_eq!(hub.asked(), 1);
    // Deploy status still says what the version may lack.
    let why = &p.stalled["builder"];
    assert!(why.contains("the hub is busy"), "{why}");
    running.stop().await.unwrap();
}

// While the unit is not in this host's settings, another host rolls past MAIN, and a right
// that only MAIN has can go. Then the unit comes back, with MAIN before it by its helper.
#[tokio::test(start_paused = true)]
async fn a_version_kept_by_a_unit_that_came_back_waits_without_its_files() {
    let (mut f, running, hub) = fleet().await;
    let (build, run) = ("20261219-100000-aaaaaa", "20261219-100001-aaaaaa");
    let mut home = f.report().await;
    f.hub("deploy")
        .doc_create(OTHER, home.clone())
        .await
        .unwrap();
    let mut unit = home["units"]["builder"].take();
    home["units"] = json!({});
    report(&f, home.clone()).await;
    limits::land_next(&f, "builder", build, run).await;
    let p = f.tick().await;
    let op = p.flight.as_ref().unwrap().op();
    assert_eq!((op.host.as_str(), op.build.as_str()), ("other", build));
    let named = hub.asked.lock().unwrap()[0]["in_use"].clone();
    assert_eq!(named, json!({"builder": [OLD, KEPT]}));
    f.opts.host = "other".into();
    f.apply(&p, &Fake::new(false)).await.unwrap();

    unit["installed"] = json!(KEPT);
    unit["build"] = json!(build);
    unit["prior"] = json!(MAIN);
    unit["prior_build"] = json!(BUILD);
    home["units"]["builder"] = unit;
    report(&f, home).await;
    assert!(f.tick().await.flight.is_none());
    *hub.blind.lock().unwrap() = true;
    let reply = limits::ask_roll(&f).await;
    assert_eq!(reply.state, hgl_ai_kit::State::Accepted);
    let p = f.tick().await;
    assert!(p.flight.is_none());
    let why = &p.stalled["builder"];
    assert!(why.contains("nobody knows its rights"), "{why}");
    // The operator can still go back to it.
    override_builder(&f, MAIN).await.unwrap();
    let p = f.tick().await;
    let flight = p.flight.as_ref().unwrap();
    assert!(flight.force.is_some());
    assert_eq!(
        (flight.op().host.as_str(), flight.op().version.as_str()),
        ("demo", MAIN)
    );
    running.stop().await.unwrap();
}

async fn report(f: &Fleet, value: Value) {
    let h = f.hub("deploy");
    let rev = h.doc_get(HOST).await.unwrap().unwrap().revision;
    h.doc_update(HOST, value, rev).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn without_an_installer_only_an_override_rolls() {
    let key = Credential::generate("signer").unwrap();
    let (f, running) = signed_memory(&key).await;
    running.stop().await.unwrap();
    let running = Deploy::new(f.opts(), key.keypair())
        .unwrap()
        .start(
            f.clients["deploy"].clone(),
            parse_stamp(BOOT).unwrap(),
            None,
        )
        .await
        .unwrap();
    f.seed_builder().await;
    let p = f.tick().await;
    assert!(p.flight.is_none());
    let why = &p.stalled["builder"];
    assert!(why.contains("no `installer`"), "{why}");
    assert_eq!(p.ways["builder"], past());
    override_builder(&f, MAIN).await.unwrap();
    assert!(f.tick().await.flight.unwrap().force.is_some());
    running.stop().await.unwrap();
}

/// The fleet wants OLD, which has no artifact, and a signed order names MAIN. The command
/// is for MAIN, also while an override of another unit has its turn, and it is accepted.
#[tokio::test(start_paused = true)]
async fn a_stalled_signed_order_names_the_way_to_its_own_version() {
    for unit in ["builder", "deploy"] {
        let key = Credential::generate("signer").unwrap();
        let (f, running) = cancelled::against_the_target_by(&key, false, false).await;
        running.stop().await.unwrap();
        let running = Deploy::new(f.opts(), key.keypair())
            .unwrap()
            .start(
                f.clients["deploy"].clone(),
                parse_stamp(BOOT).unwrap(),
                None,
            )
            .await
            .unwrap();
        let p = f.tick().await;
        assert!(p.flight.is_none());
        assert_eq!(p.wanted["builder"], OLD);
        let why = &p.stalled["builder"];
        assert!(why.contains("no `installer`"), "{why}");
        assert_eq!(p.ways.get("builder"), Some(&past()));

        let item = format!("{unit}@{MAIN}");
        let words = [
            "deploy",
            "override",
            "roll",
            &item,
            "--reason",
            "no installer",
        ];
        hgl_ai_deploy::command(f.hub("operator"), &words.map(String::from))
            .await
            .unwrap();
        let p = f.tick().await;
        let flight = p.flight.as_ref().unwrap();
        assert!(flight.force.is_some());
        assert_eq!(
            (flight.op().unit.as_str(), flight.op().version.as_str()),
            (unit, MAIN)
        );
        if unit == "deploy" {
            assert_eq!(p.ways.get("builder"), Some(&past()));
        }
        running.stop().await.unwrap();
    }
}
