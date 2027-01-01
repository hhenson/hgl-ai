//! A unit's version can be an earlier commit than the landing that built it.
use super::*;

pub(super) const NEXT: &str = "3333333333333333333333333333333333333333";
const VERSION: &str = "4444444444444444444444444444444444444444";
pub(super) const NEW_BUILD: &str = "20261218-191000-aaaaaa";
pub(super) const NEW_RUN: &str = "20261218-191100-aaaaaa";
const NEW_PACKAGE: &str = "20261218-191200-bbbbbb";
const PACKAGE_RUN: &str = "20261218-191300-bbbbbb";

// The archive has only the landing, never the version's own commit.
pub(super) async fn land(f: &Fleet, units: &[&str]) {
    let old = f.opts.manifests.join(MAIN);
    for unit in units {
        let dir = f.opts.manifests.join(NEXT).join(unit);
        std::fs::create_dir_all(&dir).unwrap();
        for file in std::fs::read_dir(old.join(unit)).unwrap() {
            let file = file.unwrap();
            std::fs::copy(file.path(), dir.join(file.file_name())).unwrap();
        }
    }
    let mut landed = example("lander/evt.lander.landed.v1.examples/ok/by-rules");
    let body = &mut landed["body"];
    body["merge"]["resulting_main"] = json!(NEXT);
    body["merge"]["merge_commit"] = json!(NEXT);
    body["merge"]["previous_main"] = json!(MAIN);
    body["units"] = units
        .iter()
        .map(|unit| json!({"unit":unit,"platforms":["linux-x86_64"]}))
        .collect();
    f.check("evt.lander.landed.v1", body);
    let about = serde_json::from_value(landed["env"]["about"].clone()).unwrap();
    f.hub("lander")
        .publish(
            Draft::new("evt.lander.landed", landed["body"].clone())
                .id(LANDED_NEXT)
                .about(about),
        )
        .await
        .unwrap();
}

// The build of `from`, made again as `id` at another landing.
pub(super) async fn build(f: &Fleet, from: &str, id: &str, head: &str, version: &str) -> Value {
    let mut b = f.work("builder", "build", from).await;
    b["id"] = json!(id);
    b["head"] = json!(head);
    b["base_sha"] = json!(head);
    b["version"] = json!(version);
    for key in ["id", "head"] {
        b["asked"]["event"]["body"][key] = b[key].clone();
    }
    b
}

pub(super) async fn verdict(f: &Fleet, id: &str, build: &Value) {
    let mut v = f.work("tester", "run", RUN).await;
    v["id"] = json!(id);
    v["build"] = build["id"].clone();
    for key in ["unit", "head", "base_sha"] {
        v[key] = build[key].clone();
    }
    for key in ["unit", "build"] {
        v["asked"]["event"][key] = v[key].clone();
    }
    f.result(v).await;
}

#[tokio::test(start_paused = true)]
async fn a_landing_rolls_the_version_that_its_build_names() {
    let (f, running) = memory().await;
    let row = |version: &str, build: &str| json!([{"unit":"builder","version":version,"platform":"linux","arch":"x86_64","build":build}]);
    f.seed_with_package("builder", Some(row(MAIN, BUILD))).await;
    f.pin(&["deploy"]).await;
    land(&f, &["builder", "release"]).await;
    // The first attempt did not run, so it names only the landing.
    let mut missing =
        example("builder/evt.builder.not_run.v1.examples/ok/no-builder")["body"].clone();
    missing["purpose"] = json!("artifact");
    missing["head"] = json!(NEXT);
    missing["arch"] = json!("x86_64");
    missing["unit"] = json!("builder");
    let lost = missing["id"].as_str().unwrap().to_owned();
    f.publish("builder", "not_run", missing).await;

    let b = build(&f, BUILD, NEW_BUILD, NEXT, VERSION).await;
    f.result(b.clone()).await;
    verdict(&f, NEW_RUN, &b).await;
    let mut package = build(&f, PACKAGE, NEW_PACKAGE, NEXT, NEXT).await;
    package["packed"] = row(VERSION, NEW_BUILD);
    f.result(package.clone()).await;
    verdict(&f, PACKAGE_RUN, &package).await;

    let mut p = tokio::select! {
        p = f.tick() => p,
        _ = f.answer("builder", "req.builder.again", Value::Null) => {
            panic!("retried an attempt that a later build replaced")
        }
    };
    assert_eq!(p.wanted["builder"], VERSION);
    assert_eq!(p.inputs(NEXT)["builder"], VERSION);
    assert_eq!(p.builds[&lost].version, VERSION);
    let mut rolled = Vec::new();
    while let Some(flight) = &p.flight {
        let op = flight.op();
        rolled.push((op.unit.clone(), op.version.clone(), op.build.clone()));
        f.apply(&p, &Fake::new(false)).await.unwrap();
        p = f.tick().await;
    }
    rolled.sort();
    let row = |unit: &str, version: &str, build: &str| (unit.into(), version.into(), build.into());
    assert_eq!(
        rolled,
        [
            row("builder", VERSION, NEW_BUILD),
            row("release", NEXT, NEW_PACKAGE)
        ],
        "{:?} {:?}",
        p.blocked,
        p.stalled
    );
    let entry = &p.release.units["builder"];
    assert_eq!(entry.version, VERSION);
    assert_eq!(entry.commit.as_deref(), Some(NEXT));
    assert_eq!(f.report().await["units"]["builder"]["installed"], VERSION);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_build_of_no_landing_or_of_a_second_version_is_never_rolled() {
    let (f, running) = memory().await;
    f.seed().await;
    f.pin(&["deploy"]).await;
    // No landing has this head yet.
    let early = "20261218-190000-cccccc";
    let b = build(&f, BUILD, early, NEXT, VERSION).await;
    f.result(b.clone()).await;
    verdict(&f, "20261218-190100-cccccc", &b).await;
    // Another build of this landing already named its version.
    let other = "20261218-190200-dddddd";
    let b = build(&f, BUILD, other, MAIN, VERSION).await;
    f.result(b.clone()).await;
    verdict(&f, "20261218-190300-dddddd", &b).await;
    let p = f.tick().await;
    assert_eq!(p.wanted["builder"], MAIN);
    assert!(p.heads.is_empty() && !p.builds.contains_key(other));
    assert_eq!(p.flight.as_ref().unwrap().op().build, BUILD);
    f.apply(&p, &Fake::new(false)).await.unwrap();

    // The landing comes after its build, which then counts.
    land(&f, &["builder"]).await;
    let p = f.tick().await;
    assert_eq!(p.heads["builder"][VERSION], NEXT);
    assert_eq!(p.wanted["builder"], VERSION);
    assert_eq!(p.flight.as_ref().unwrap().op().build, early);
    // A second version of this landing, and its version at another commit.
    for (late, head, version) in [
        ("20261218-192000-eeeeee", NEXT, NEXT),
        ("20261218-192100-eeeeee", VERSION, VERSION),
    ] {
        let b = build(&f, BUILD, late, head, version).await;
        f.result(b).await;
        assert!(!f.tick().await.builds.contains_key(late), "{version}");
    }
    running.stop().await.unwrap();
}

// `unskip` gives an event again, also after the build named the version.
#[tokio::test(start_paused = true)]
async fn a_landing_given_again_stays_with_the_version_of_its_build() {
    let (f, running) = memory().await;
    let row = |version: &str, build: &str| json!([{"unit":"builder","version":version,"platform":"linux","arch":"x86_64","build":build}]);
    f.seed_with_package("builder", Some(row(MAIN, BUILD))).await;
    f.pin(&["builder", "release", "deploy"]).await;
    land(&f, &["builder", "release"]).await;
    let b = build(&f, BUILD, NEW_BUILD, NEXT, VERSION).await;
    f.result(b).await;
    let before = f.tick().await;
    assert_eq!(before.wanted["builder"], VERSION);
    land(&f, &["builder", "release"]).await;
    let p = f.tick().await;
    let facts = |p: &Plan| {
        json!([
            p.landed,
            p.heads,
            p.wanted,
            p.main_versions,
            p.release_inputs
        ])
    };
    assert_eq!(facts(&p), facts(&before));
    assert_eq!(
        json!(p.places)["landings"],
        json!(before.places)["landings"]
    );
    assert_eq!(p.inputs(NEXT)["builder"], VERSION);
    running.stop().await.unwrap();
}

// The version was asked for by its landing, before any build named it.
#[tokio::test(start_paused = true)]
async fn a_request_for_a_landing_follows_it_to_its_version() {
    let (f, running) = memory().await;
    f.seed().await;
    f.pin(&["builder", "deploy"]).await;
    land(&f, &["builder"]).await;
    f.tick().await;
    let h = f.hub("deploy");
    let until = h.clock().now() + chrono::Duration::seconds(30);
    let ask = Draft::new("req.deploy.roll", json!({"unit":"builder","version":NEXT})).id("ask");
    h.request(ask, until).await.unwrap();
    f.pin(&["deploy"]).await;
    assert!(f.tick().await.asks["ask"].set_at.is_some());
    let b = build(&f, BUILD, NEW_BUILD, NEXT, VERSION).await;
    f.result(b.clone()).await;
    verdict(&f, NEW_RUN, &b).await;
    let p = f.tick().await;
    assert_eq!(p.asks["ask"].version, VERSION);
    let flight = p.flight.as_ref().expect("a roll");
    assert_eq!(flight.op().version, VERSION);
    f.apply(&p, &Fake::new(false)).await.unwrap();
    let p = f.tick().await;
    assert!(p.asks.is_empty() && p.closed.is_empty() && p.flight.is_none());
    running.stop().await.unwrap();
}
