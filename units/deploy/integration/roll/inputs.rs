//! What a release packed, where the set did not see every landing.
use super::*;

const NEXT: &str = "3333333333333333333333333333333333333333";
// `main` before the landing that is before that of OLD.
const BEFORE: &str = "8888888888888888888888888888888888888888";
const PACKED: &str = "20261218-160001-123456";
const PACKED_RUN: &str = "20261218-170001-123456";
const NEXT_BUILD: &str = "20261218-180001-123456";
const EARLIER: &str = "landed-earlier";

pub(super) async fn land(f: &Fleet, id: &str, version: &str, unit: &str) {
    let mut m = example("lander/evt.lander.landed.v1.examples/ok/by-rules");
    m["body"]["merge"]["resulting_main"] = json!(version);
    m["body"]["merge"]["merge_commit"] = json!(version);
    m["body"]["merge"]["previous_main"] = json!(match version {
        OLD => FIRST_MAIN,
        _ => BEFORE,
    });
    m["body"]["units"] = json!([{"unit":unit,"platforms":["linux-x86_64"]}]);
    f.check("evt.lander.landed.v1", &m["body"]);
    let event = Draft::new("evt.lander.landed", m["body"].clone())
        .id(id)
        .about(serde_json::from_value(m["env"]["about"].clone()).unwrap());
    f.hub("lander").publish(event).await.unwrap();
}

async fn change(f: &Fleet, change: impl FnOnce(&mut Value)) {
    let h = f.hub("deploy");
    let mut d = h.doc_get(SET).await.unwrap().unwrap();
    change(&mut d.value);
    h.doc_update(SET, d.value, d.revision).await.unwrap();
}

fn remove(v: &mut Value, key: &str) {
    v.as_object_mut().unwrap().remove(key);
}

// builder@OLD landed first and is unchanged in the release tree of MAIN.
async fn seed(f: &Fleet, ask: impl FnOnce(&mut Value)) {
    land(f, EARLIER, OLD, "builder").await;
    let packed = json!([{
        "unit":"builder","version":OLD,"platform":"linux","arch":"x86_64","build":PACKED
    }]);
    f.seed_with_package("builder", Some(packed)).await;
    f.pin(&["builder", "deploy"]).await;
    let mut b = f.work("builder", "build", BUILD).await;
    let mut v = f.work("tester", "run", RUN).await;
    for doc in [&mut b, &mut v] {
        for key in ["version", "head", "base_sha"] {
            if doc.get(key).is_some() {
                doc[key] = json!(OLD);
            }
        }
    }
    b["id"] = json!(PACKED);
    b["asked"]["event"]["id"] = json!(EARLIER);
    b["asked"]["event"]["body"]["id"] = json!(PACKED);
    b["asked"]["event"]["body"]["head"] = json!(OLD);
    ask(&mut b);
    v["id"] = json!(PACKED_RUN);
    v["build"] = json!(PACKED);
    v["asked"]["event"]["build"] = json!(PACKED);
    f.result(b).await;
    f.result(v).await;
    f.tick().await;
}

// The landing of MAIN touched the release alone, and the set began later
// than the landing of what it packed.
fn release_only(set: &mut Value) {
    for map in ["landed", "wanted", "main_versions", "units"] {
        if set[map].is_object() {
            remove(&mut set[map], "builder");
        }
    }
    set["release_inputs"] = json!({MAIN:{"release":MAIN,"deploy":MAIN}});
    for map in ["landings", "wanted", "main_versions"] {
        remove(&mut set["places"][map], "builder");
    }
}

#[tokio::test(start_paused = true)]
async fn a_release_only_landing_rolls_with_the_unchanged_units_it_packs() {
    let (f, running) = memory().await;
    seed(&f, |_| ()).await;
    change(&f, release_only).await;
    let p = f.tick().await;
    assert_eq!(
        p.flight.as_ref().map(|f| f.op().build.as_str()),
        Some(PACKAGE),
        "{:?}",
        p.blocked
    );
    // One platform of a gate is no complete landing of the unit itself.
    assert!(!p.landed.contains_key("builder"));
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["release"]["build"], PACKAGE);
    // The inputs stay for as long as the release is installed.
    let p = f.tick().await;
    assert!(p.builds.contains_key(PACKED) && p.runs.contains_key(PACKED));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_expired_landing_leaves_the_builders_record() {
    let (f, running) = memory().await;
    seed(&f, |b| b["asked"]["event"]["id"] = json!("expired")).await;
    change(&f, release_only).await;
    let p = f.tick().await;
    assert_eq!(p.flight.as_ref().unwrap().op().build, PACKAGE);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_rollback_reaches_a_release_from_before_the_upgrade() {
    let (f, running) = memory().await;
    seed(&f, |_| ()).await;
    // Only builder@OLD had landed when MAIN did.
    change(&f, |set| {
        remove(&mut set["landed"]["builder"], MAIN);
        for map in ["wanted", "main_versions"] {
            set[map]["builder"] = json!(OLD);
        }
        set["landed"]["release"][NEXT] = json!(["linux-x86_64"]);
        set["wanted"]["release"] = json!(NEXT);
        set["main_versions"]["release"] = json!(NEXT);
        set["release_inputs"] = json!({});
        remove(set, "places");
    })
    .await;
    let dir = f.dir.path().join(NEXT).join("release");
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = f.dir.path().join(MAIN).join("release/unit.toml");
    std::fs::copy(manifest, dir.join("unit.toml")).unwrap();
    let h = f.hub("deploy");
    let mut d = h.doc_get(HOST).await.unwrap().unwrap();
    d.value["units"]["builder"]["build"] = json!(PACKED);
    let release = &mut d.value["units"]["release"];
    release["installed"] = json!(NEXT);
    release["build"] = json!(NEXT_BUILD);
    release["prior"] = json!(MAIN);
    release["prior_build"] = json!(PACKAGE);
    h.doc_update(HOST, d.value, d.revision).await.unwrap();
    hgl_ai_deploy::command(h, &["deploy", "rollback", "release"].map(String::from))
        .await
        .unwrap();
    let p = f.tick().await;
    let op = p.flight.as_ref().map(|f| f.op());
    assert_eq!(
        op.map(|op| op.build.as_str()),
        Some(PACKAGE),
        "{:?}",
        p.stalled
    );
    let helper = Fake::new(false);
    *helper.image.lock().unwrap() = Inspection::Complete {
        installed: Image {
            version: NEXT.into(),
            build: NEXT_BUILD.into(),
        },
        previous: None,
    };
    f.apply(&p, &helper).await.unwrap();
    assert_eq!(f.report().await["units"]["release"]["build"], PACKAGE);
    running.stop().await.unwrap();
}

async fn refused(ask: impl FnOnce(&mut Value), set: impl FnOnce(&mut Value), reason: &str) {
    let (f, running) = memory().await;
    seed(&f, ask).await;
    change(&f, |v| {
        release_only(v);
        set(v);
    })
    .await;
    let p = f.tick().await;
    assert!(p.flight.is_none(), "{reason}");
    assert!(p.stalled["release"].contains(reason), "{:?}", p.stalled);
    assert_eq!(p.release_inputs[MAIN].get("builder"), None);
    let forced = ["deploy", "override", "roll", &format!("release@{MAIN}")]
        .into_iter()
        .chain(["--reason", "inputs unknown"])
        .map(String::from)
        .collect::<Vec<_>>();
    assert!(
        hgl_ai_deploy::command(f.hub("operator"), &forced)
            .await
            .is_err()
    );
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_artifact_that_no_landing_asked_for_is_no_input() {
    refused(by_hand, |_| (), "no landing for packed artifact").await;
}

#[tokio::test(start_paused = true)]
async fn an_artifact_must_name_the_landing_of_its_own_version() {
    let other = |b: &mut Value| b["asked"]["event"]["body"]["head"] = json!(MAIN);
    refused(other, |_| (), "no landing for packed artifact").await;
    let event = |b: &mut Value| b["asked"]["event"]["id"] = json!(LANDED);
    refused(event, |_| (), "names another landing").await;
}

#[tokio::test(start_paused = true)]
async fn known_landings_must_agree_with_the_packed_version() {
    // NEXT landed between the packed version and the release, or after an
    // expired one.
    for id in [EARLIER, "expired"] {
        let ask = |b: &mut Value| b["asked"]["event"]["id"] = json!(id);
        let between = |set: &mut Value| {
            let release = set["places"]["landings"]["release"][MAIN].clone();
            set["places"]["landings"]["builder"] = json!({NEXT:release});
        };
        refused(ask, between, "holds builder").await;
    }
    let late = |set: &mut Value| {
        set["landed"]["builder"] = json!({OLD:["linux-x86_64"]});
        set["places"]["landings"]["builder"] = json!({OLD:1000});
    };
    // The hub no longer has its event. That one would give the first place.
    let ask = |b: &mut Value| b["asked"]["event"]["id"] = json!("expired");
    refused(ask, late, "landed after release").await;
}

// The set knows the landing of builder@OLD, not what the release packed: one
// in between was dropped.
fn landed_input(set: &mut Value) {
    release_only(set);
    set["landed"]["builder"] = json!({OLD:["linux-x86_64"]});
    set["places"]["landings"]["builder"] = json!({OLD:1});
    set["fences"]["landings"]["builder"] = json!([[2, 2]]);
}

fn by_hand(b: &mut Value) {
    let mut ask = example("builder/req.builder.run.v2.examples/ok/ready");
    ask["body"] = b["asked"]["event"]["body"].clone();
    b["asked"] = json!({"request":ask});
}

#[tokio::test(start_paused = true)]
async fn a_known_landing_of_the_version_does_not_stand_for_the_artifacts_own() {
    refused(by_hand, landed_input, "no landing for packed artifact").await;
}

// Another package of MAIN, with the build that it packs.
async fn repack(f: &Fleet, id: &str, input: &str) {
    let mut package = f.work("builder", "build", PACKAGE).await;
    package["id"] = json!(id);
    package["asked"]["event"]["body"]["id"] = json!(id);
    package["packed"][0]["build"] = json!(input);
    f.result(package).await;
    let mut run = f.work("tester", "run", "20261218-172235-123456").await;
    run["id"] = json!(format!("{}abcdef", &id[..16]));
    run["build"] = json!(id);
    run["asked"]["event"]["build"] = json!(id);
    f.result(run).await;
}

#[tokio::test(start_paused = true)]
async fn each_packed_artifact_needs_its_own_landing() {
    let (f, running) = memory().await;
    seed(&f, |_| ()).await;
    f.pin(&["builder", "deploy", "release"]).await;
    change(&f, release_only).await;
    change(&f, |set| set["flight"] = Value::Null).await;
    f.tick().await;
    // The same version, built by hand and packed again.
    let mut b = f.work("builder", "build", PACKED).await;
    by_hand(&mut b);
    b["id"] = json!(NEXT_BUILD);
    let mut v = f.work("tester", "run", PACKED_RUN).await;
    v["id"] = json!("20261218-180002-123456");
    v["build"] = json!(NEXT_BUILD);
    v["asked"]["event"]["build"] = json!(NEXT_BUILD);
    f.result(b).await;
    f.result(v).await;
    repack(&f, "20261218-180003-123456", NEXT_BUILD).await;
    f.pin(&["builder", "deploy"]).await;
    let p = f.tick().await;
    assert!(p.flight.is_none());
    let reason = &p.stalled["release"];
    assert!(reason.contains("no landing for packed artifact") && reason.contains(NEXT_BUILD));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_package_that_is_not_selected_does_not_hold_the_release() {
    let (f, running) = memory().await;
    seed(&f, |_| ()).await;
    f.pin(&["builder", "deploy", "release"]).await;
    // An older package holds work that no artifact states, and one more
    // names another version.
    change(&f, |set| {
        release_only(set);
        set["flight"] = Value::Null;
        for map in ["builds", "runs", "verdicts"] {
            remove(
                &mut set[map],
                if map == "verdicts" {
                    "20261218-172235-123456"
                } else {
                    PACKAGE
                },
            );
        }
        remove(&mut set["places"]["builds"], PACKAGE);
        remove(&mut set["places"]["verdicts"], "20261218-172235-123456");
        remove(&mut set["places"]["runs"], "20261218-172235-123456");
    })
    .await;
    repack(&f, "20261218-150000-123456", "20261218-140000-123456").await;
    let id = "20261218-180003-123456";
    repack(&f, id, PACKED).await;
    f.pin(&["builder", "deploy"]).await;
    let p = f.tick().await;
    let op = p.flight.as_ref().map(|f| f.op().build.as_str());
    assert_eq!(op, Some(id), "{:?}", p.stalled);
    // Nor is a landing looked up for it, at any tick.
    let looked: Vec<_> = p.origins.keys().map(String::as_str).collect();
    assert_eq!(looked, [PACKED]);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_landing_before_the_release_is_kept_until_the_package_comes() {
    const LAST: &str = "4444444444444444444444444444444444444444";
    let (f, running) = memory().await;
    seed(&f, |_| ()).await;
    f.pin(&["builder", "deploy", "release"]).await;
    let run = "20261218-172235-123456";
    // builder@NEXT landed before the release and builder@LAST after it. No
    // host runs NEXT, and the package is still to come.
    change(&f, |set| {
        release_only(set);
        set["flight"] = Value::Null;
        let release = set["places"]["landings"]["release"][MAIN].clone();
        set["landed"]["builder"] = json!({NEXT:["linux-x86_64"],LAST:["linux-x86_64"]});
        set["places"]["landings"]["builder"] = json!({NEXT:release,LAST:1000});
        for map in ["wanted", "main_versions"] {
            set[map]["builder"] = json!(LAST);
            set["places"][map]["builder"] = json!(1000);
        }
        for (map, id) in [("builds", PACKAGE), ("runs", PACKAGE), ("verdicts", run)] {
            remove(&mut set[map], id);
        }
        for (map, id) in [("builds", PACKAGE), ("runs", run), ("verdicts", run)] {
            remove(&mut set["places"][map], id);
        }
    })
    .await;
    let p = f.tick().await;
    assert!(p.landed["builder"].contains_key(NEXT));
    repack(&f, "20261218-180003-123456", PACKED).await;
    f.pin(&["builder", "deploy"]).await;
    let p = f.tick().await;
    assert!(p.flight.is_none());
    let reason = &p.stalled["release"];
    assert!(
        reason.contains(&format!("holds builder {NEXT}")),
        "{reason}"
    );
    // The evidence stays, so a package that holds NEXT can still roll.
    assert!(f.tick().await.landed["builder"].contains_key(NEXT));
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_late_landing_is_compared_with_an_input_that_was_read_before_it() {
    let (f, running) = memory().await;
    seed(&f, |_| ()).await;
    f.pin(&["builder", "deploy", "release"]).await;
    // An older service took everything up to here.
    change(&f, |set| {
        release_only(set);
        set["flight"] = Value::Null;
        set["release_inputs"] = json!({});
        remove(set, "places");
    })
    .await;
    let build = "20261218-160000-555555";
    f.record("release", OLD, build, LANDED_OLD).await;
    let h = f.hub("deploy");
    let mut host = h.doc_get(HOST).await.unwrap().unwrap();
    host.value["units"]["release"]["build"] = json!(build);
    h.doc_update(HOST, host.value, host.revision).await.unwrap();
    let p = f.tick().await;
    let places = json!(p.places);
    let release = places["landings"]["release"][MAIN].as_u64().unwrap();
    assert!(places["landings"]["builder"][OLD].as_u64().unwrap() < release);
    let (mut p, rev) = Plan::load(f.hub("deploy")).await.unwrap();
    let late = replay::Stream::new().land(release, NEXT, &["builder"]);
    p.ingest(&late, "hgl-ai");
    p.save(f.hub("deploy"), rev).await.unwrap();
    f.pin(&["builder", "deploy"]).await;
    let p = f.tick().await;
    assert!(p.flight.is_none());
    let reason = &p.stalled["release"];
    assert!(
        reason.contains(&format!("holds builder {NEXT}")),
        "{reason}"
    );
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_known_landing_excludes_the_other_platforms_after_its_event_expired() {
    for certain in [false, true] {
        let (f, running) = memory().await;
        seed(&f, |b| b["asked"]["event"]["id"] = json!("expired")).await;
        change(&f, |set| {
            landed_input(set);
            set["landed"]["builder"][OLD] = json!(["macos-arm64"]);
            if certain {
                set["release_inputs"][MAIN]["builder"] = json!(OLD);
            }
        })
        .await;
        let p = f.tick().await;
        assert!(p.flight.is_none(), "{certain}");
        let reason = &p.stalled["release"];
        assert!(reason.contains("no known landing of builder"), "{reason}");
        running.stop().await.unwrap();
    }
}

const MAC: &str = "macos-arm64";
const MAC_PACKAGE: &str = "20261218-180004-123456";

fn to_mac(doc: &mut Value, id: &str) {
    doc["id"] = json!(id);
    doc["platform"] = json!("macos");
    doc["arch"] = json!("aarch64");
    let body = &mut doc["asked"]["event"]["body"];
    if body.is_object() {
        body["id"] = json!(id);
        body["platform"] = json!("macos");
        body["arch"] = json!("aarch64");
    }
}

// A Mac build of builder at `version`, with its release tests.
async fn mac_input(f: &Fleet, version: &str, input: &str, run: &str) {
    for (doc, id) in [("build", PACKED), ("run", PACKED_RUN)] {
        let unit = if doc == "build" { "builder" } else { "tester" };
        let mut d = f.work(unit, doc, id).await;
        let new = if doc == "build" { input } else { run };
        to_mac(&mut d, new);
        for key in ["version", "head", "base_sha"] {
            if d.get(key).is_some() {
                d[key] = json!(version);
            }
        }
        if doc == "build" {
            d["asked"]["event"]["body"]["head"] = json!(version);
        } else {
            d["build"] = json!(input);
            d["asked"]["event"]["build"] = json!(input);
        }
        f.result(d).await;
    }
}

// A Mac package of MAIN that holds builder at `version`. All landing events
// of builder have expired, and the set knows none of their places.
async fn mac_package(f: &Fleet, version: &str) {
    let input = "20261218-180005-123456";
    mac_input(f, version, input, "20261218-180006-123456").await;
    let mut package = f.work("builder", "build", PACKAGE).await;
    to_mac(&mut package, MAC_PACKAGE);
    package["packed"] = json!([{
        "unit":"builder","version":version,"platform":"macos","arch":"aarch64","build":input
    }]);
    f.result(package).await;
    let mut run = f.work("tester", "run", "20261218-172235-123456").await;
    to_mac(&mut run, "20261218-180007-123456");
    run["build"] = json!(MAC_PACKAGE);
    run["asked"]["event"]["build"] = json!(MAC_PACKAGE);
    f.result(run).await;
    let path = f.dir.path().join(MAIN).join("release/release.toml");
    let mut list: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let platforms = list["release"][0]["platform"].as_array_mut().unwrap();
    let mut mac = platforms[0].clone();
    mac.as_table_mut()
        .unwrap()
        .insert("name".into(), MAC.into());
    platforms.retain(|row| row["name"].as_str() != Some(MAC));
    platforms.push(mac);
    std::fs::write(path, toml::to_string(&list).unwrap()).unwrap();
}

async fn override_release(f: &Fleet, builds: &[&str]) -> Result<Value> {
    let target = format!("release@{MAIN}");
    let mut args = vec!["deploy", "override", "roll", &target, "--reason", "test"];
    for build in builds {
        args.extend(["--build", build]);
    }
    let args: Vec<_> = args.into_iter().map(String::from).collect();
    hgl_ai_deploy::command(f.hub("operator"), &args).await
}

async fn two_platforms(version: &str) -> (Fleet, hgl_ai_kit::Running) {
    let (f, running) = memory().await;
    seed(&f, |b| b["asked"]["event"]["id"] = json!("expired")).await;
    f.pin(&["builder", "deploy", "release"]).await;
    mac_package(&f, version).await;
    // Both packages are known before anyone names them.
    f.tick().await;
    change(&f, |set| {
        release_only(set);
        set["flight"] = Value::Null;
        set["landed"]["release"][MAIN] = json!(["linux-x86_64", MAC]);
    })
    .await;
    (f, running)
}

#[tokio::test(start_paused = true)]
async fn the_packages_of_a_release_come_from_one_tree() {
    for version in [OLD, NEXT] {
        let (f, running) = two_platforms(version).await;
        f.pin(&["builder", "deploy"]).await;
        let p = f.tick().await;
        let op = p.flight.as_ref().map(|f| f.op().build.as_str());
        if version == OLD {
            assert_eq!(op, Some(PACKAGE), "{:?}", p.stalled);
        } else {
            assert_eq!(op, None);
            let reason = &p.stalled["release"];
            assert!(reason.contains("cannot pack both builder"), "{reason}");
        }
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn an_override_takes_its_packages_from_one_tree() {
    let both = [PACKAGE, MAC_PACKAGE];
    let (f, running) = two_platforms(NEXT).await;
    let error = override_release(&f, &both).await.unwrap_err().to_string();
    assert!(error.contains("cannot pack both builder"), "{error}");
    running.stop().await.unwrap();

    let (f, running) = two_platforms(OLD).await;
    override_release(&f, &both).await.unwrap();
    let p = f.tick().await;
    let flight = p.flight.as_ref().unwrap();
    assert_eq!(flight.op().build, PACKAGE);
    // The agent compares them again.
    let id = flight.request.clone().unwrap();
    let h = f.hub("builder");
    let key = format!("doc.builder.build.{MAC_PACKAGE}");
    let mut d = h.doc_get(&key).await.unwrap().unwrap();
    assert_eq!(p.asks[&id].builds[MAC], MAC_PACKAGE);
    d.value["packed"][0]["version"] = json!(NEXT);
    h.doc_update(&key, d.value, d.revision).await.unwrap();
    let local = Fake::new(false);
    f.apply(&p, &local).await.unwrap();
    assert!(local.calls.lock().unwrap().is_empty());
    assert_eq!(f.report().await["units"]["release"]["build"], BASE);
    running.stop().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_package_for_no_host_does_not_stop_an_override() {
    for builds in [&[][..], &[PACKAGE]] {
        let (f, running) = two_platforms(OLD).await;
        // No record is left of the work that the Mac package holds.
        let h = f.hub("builder");
        let key = format!("doc.builder.build.{MAC_PACKAGE}");
        let mut d = h.doc_get(&key).await.unwrap().unwrap();
        d.value["packed"][0]["build"] = json!("20261218-140000-123456");
        h.doc_update(&key, d.value, d.revision).await.unwrap();
        override_release(&f, builds).await.unwrap();
        let p = f.tick().await;
        let op = p.flight.as_ref().map(|f| f.op().build.as_str());
        assert_eq!(op, Some(PACKAGE), "{:?}", p.blocked);
        running.stop().await.unwrap();
    }
}

// The release also runs on a Mac, and nothing but its proof holds it.
async fn release_on_a_mac(f: &Fleet) {
    let text = format!("name = 'release'\njob = 'demo'\nplatforms = ['linux-x86_64', '{MAC}']\n");
    std::fs::write(f.dir.path().join(MAIN).join("release/unit.toml"), text).unwrap();
    let mut mac = f.report().await;
    mac["platform"] = json!(MAC);
    let units = mac["units"].as_object_mut().unwrap();
    units.retain(|unit, _| unit == "release");
    let h = f.hub("deploy");
    h.doc_create("doc.deploy.host.mac", mac).await.unwrap();
    f.pin(&["builder", "deploy"]).await;
}

// The same package, made without a step.
fn marked_package(mut package: Value, id: &str) -> Value {
    to_mac(&mut package, id);
    package["steps"][1] = json!({"name":"clippy","status":"skipped",
        "reason":"left out by the override (without)"});
    package["without"] = json!("clippy");
    package
}

/// The Mac package failed, and builder made one without a step. It is named only where it
/// holds the versions of the Linux package, also behind newer ones that do not.
#[tokio::test(start_paused = true)]
async fn deploy_status_names_only_packages_from_one_tree() {
    const FAILED: &str = "20261218-180008-123456";
    const MARKED: &str = "20261218-180009-123456";
    for version in [OLD, NEXT] {
        let (f, running) = two_platforms(version).await;
        release_on_a_mac(&f).await;

        let package = f.work("builder", "build", MAC_PACKAGE).await;
        let mut failed = package.clone();
        to_mac(&mut failed, FAILED);
        failed["status"] = json!("fail");
        failed["steps"][0]["status"] = json!("fail");
        remove(&mut failed, "test");
        f.result(failed).await;
        let mut marked = marked_package(package, MARKED);
        f.result(marked.clone()).await;
        if version == OLD {
            let input = "20261218-180020-123456";
            mac_input(&f, NEXT, input, "20261218-180021-123456").await;
            marked["packed"][0]["version"] = json!(NEXT);
            marked["packed"][0]["build"] = json!(input);
            for n in 0..4 {
                to_mac(&mut marked, &format!("20261218-18001{n}-123456"));
                f.result(marked.clone()).await;
            }
            f.tick().await;
            let newest = "20261218-180013-123456";
            let mixed = override_release(&f, &[PACKAGE, newest]).await;
            let why = mixed.unwrap_err().to_string();
            assert!(why.contains("cannot pack both builder"), "{why}");
        }

        let p = f.tick().await;
        let way = &p.ways["release"];
        let done = override_release(&f, &[PACKAGE, MARKED]).await;
        if version == OLD {
            let named = format!("--build {PACKAGE} --build {MARKED}");
            assert!(way.contains(&named), "{way}");
            done.unwrap();
        } else {
            let without = format!("hgl-ai build override without {FAILED} STEP --reason TEXT");
            assert_eq!(*way, without);
            let why = done.unwrap_err().to_string();
            assert!(why.contains("cannot pack both builder"), "{why}");
        }
        running.stop().await.unwrap();
    }
}

/// Both complete packages passed, from two trees. One without a step has the Linux versions.
#[tokio::test(start_paused = true)]
async fn deploy_status_names_a_marked_package_where_the_complete_ones_do_not_go_together() {
    const MARKED: &str = "20261218-180009-123456";
    let (f, running) = two_platforms(NEXT).await;
    release_on_a_mac(&f).await;
    let p = f.tick().await;
    assert!(p.stalled["release"].contains("cannot pack both builder"));
    assert!(!p.ways.contains_key("release"), "{:?}", p.ways);

    let input = "20261218-180020-123456";
    mac_input(&f, OLD, input, "20261218-180021-123456").await;
    let package = f.work("builder", "build", MAC_PACKAGE).await;
    let mut marked = marked_package(package, MARKED);
    marked["packed"][0]["version"] = json!(OLD);
    marked["packed"][0]["build"] = json!(input);
    f.result(marked).await;
    let p = f.tick().await;
    let named = format!("--build {PACKAGE} --build {MARKED}");
    assert!(p.ways["release"].contains(&named), "{:?}", p.ways);

    // Also while the complete one is asked for again, and once builder has accepted that.
    replace(
        f.hub("builder"),
        &format!("doc.builder.build.{MAC_PACKAGE}"),
    )
    .await;
    let p = f.tick().await;
    assert!(p.retries.contains_key(MAC_PACKAGE), "{:?}", p.retries);
    assert!(p.ways["release"].contains(&named), "{:?}", p.ways);
    let (p, asked) = tokio::join!(
        f.tick(),
        f.answer(
            "builder",
            "req.builder.again",
            json!({"id":"20261218-191001-abcdef"})
        )
    );
    assert_eq!(asked.body["id"], MAC_PACKAGE);
    assert!(p.ways["release"].contains(&named), "{:?}", p.ways);
    override_release(&f, &[PACKAGE, MARKED]).await.unwrap();
    running.stop().await.unwrap();
}
