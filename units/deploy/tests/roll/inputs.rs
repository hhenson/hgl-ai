//! What a release packed, where the set did not see every landing.
use super::*;

const NEXT: &str = "3333333333333333333333333333333333333333";
const PACKED: &str = "20261218-160001-123456";
const PACKED_RUN: &str = "20261218-170001-123456";
const NEXT_BUILD: &str = "20261218-180001-123456";
const EARLIER: &str = "landed-earlier";

async fn land(f: &Fleet, id: &str, version: &str, unit: &str) {
    let mut m = example("lander/evt.lander.landed.v1.examples/ok/by-rules");
    m["body"]["merge"]["resulting_main"] = json!(version);
    m["body"]["merge"]["merge_commit"] = json!(version);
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
    for map in ["landed", "wanted", "main_versions", "units", "recovered"] {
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
    assert_eq!(p.release_inputs[MAIN]["builder"], OLD);
    // One platform of a gate is no complete landing of the unit itself.
    assert!(!p.landed.contains_key("builder"));
    f.apply(&p, &Fake::new(false)).await.unwrap();
    assert_eq!(f.report().await["units"]["release"]["build"], PACKAGE);
    // The inputs stay for as long as the release is installed.
    let p = f.tick().await;
    assert_eq!(p.release_inputs[MAIN]["builder"], OLD);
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
    let by_hand = |b: &mut Value| {
        let mut ask = example("builder/req.builder.run.v2.examples/ok/ready");
        ask["body"] = b["asked"]["event"]["body"].clone();
        b["asked"] = json!({"request":ask});
    };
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
    refused(|_| (), late, "landed after release").await;
}
