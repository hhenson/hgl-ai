//! Work whose builder event and tester record are of the second version.
//! Its seat is in parts, and it is proof only through the artifact.
use super::*;

const SIDE: &str = "20261218-161005-100005";
const SIDE_RUN: &str = "20261218-172005-100005";

async fn built(f: &Fleet, v: u64, mut body: Value) {
    body.as_object_mut().unwrap().remove("asked");
    f.check(&format!("evt.builder.built.v{v}"), &body);
    let event = Draft::new("evt.builder.built", body).v(v as u32);
    f.hub("builder").publish(event).await.unwrap();
}

async fn store(f: &Fleet, unit: &str, kind: &str, doc: &Value) {
    let key = format!("doc.{unit}.{kind}.{}", doc["id"].as_str().unwrap());
    f.hub(unit).doc_create(&key, doc.clone()).await.unwrap();
}

struct Work {
    side: Value,
    source: Value,
    artifact: Value,
    run: Value,
}

// A worker's Ready build or a gate, with its tests, restated for the artifact.
async fn work(f: &Fleet, purpose: &str) -> Work {
    f.seed().await;
    f.pin(&["deploy"]).await;
    let (mut artifact, mut run) = fresh_pair(f).await;
    let mut side = maker_record(SIDE, purpose, &run["tree"]);
    artifact["tree"] = run["tree"].clone();
    artifact["reused"] = json!({"from":SIDE,"how":"pass","host":"lab1"});
    let mut source = run.clone();
    source["id"] = json!(SIDE_RUN);
    source["head"] = side["head"].clone();
    for (key, value) in [("build", SIDE), ("purpose", purpose)] {
        source[key] = json!(value);
        source["asked"]["event"][key] = json!(value);
    }
    if purpose == "ready" {
        let seat = json!({"kind":"worker","role":"impl","repo":"hgl-ai","issue":7});
        source.as_object_mut().unwrap().remove("base_sha");
        side.as_object_mut().unwrap().remove("notify");
        side["notify_parts"] = seat.clone();
        let ask = &mut side["asked"]["request"];
        ask["body"].as_object_mut().unwrap().remove("notify");
        ask["env"].as_object_mut().unwrap().remove("seat");
        ask["env"]["seat_parts"] = seat.clone();
        source["asked"]["event"]["ask"] = ask["env"]["id"].clone();
        source["asked"]["event"]["notify_parts"] = seat.clone();
        source["notify_parts"] = seat;
    } else {
        source["base_sha"] = side["base_sha"].clone();
    }
    run["reused"] = json!({"from":SIDE_RUN,"how":"pass","host":"test-a"});
    Work {
        side,
        source,
        artifact,
        run,
    }
}

async fn publish(f: &Fleet, w: &Work) {
    for doc in [&w.side, &w.artifact] {
        store(f, "builder", "build", doc).await;
        built(f, 2, doc.clone()).await;
    }
    store(f, "tester", "run", &w.source).await;
    f.result(w.run.clone()).await;
}

#[tokio::test(start_paused = true)]
async fn both_versions_prove_an_artifact_and_a_failed_roll_goes_back() {
    for purpose in ["gate", "ready"] {
        let (f, running) = memory().await;
        let w = work(&f, purpose).await;
        f.check("doc.tester.run.v2", &w.source);
        publish(&f, &w).await;
        let before = f.tick().await;
        assert_eq!(before.flight.as_ref().unwrap().op().build, FRESH_BUILD);
        // The Ready or gate build is no artifact, and a replay changes nothing.
        assert!(!before.builds.contains_key(SIDE));
        built(&f, 2, w.side.clone()).await;
        built(&f, 1, w.artifact.clone()).await;
        let p = f.tick().await;
        assert_eq!(p.flight.unwrap().id(), before.flight.unwrap().id());
        assert_eq!(json!(p.builds), json!(before.builds));
        let (p, _) = Plan::load(f.hub("deploy")).await.unwrap();
        let local = Fake::new(true);
        let ((), _) = tokio::join!(
            async { f.apply(&p, &local).await.unwrap() },
            f.answer("rules", "req.rules.set", json!({"changed":1}))
        );
        let report = f.report().await;
        assert_eq!(report["units"]["builder"]["build"], BASE);
        assert_eq!(report["units"]["builder"]["state"], "idle");
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_wrong_asker_under_reused_work_is_no_proof() {
    let seat = || json!({"kind":"worker","role":"impl","repo":"hgl-ai","issue":7});
    let other = || json!({"kind":"worker","role":"impl","repo":"hgl-ai","issue":8});
    // The purpose, and what is wrong in the source of the tests or in its build.
    type Change = fn(&mut Work, Value);
    let cases: [(&str, &str, Change, Value); 8] = [
        (
            "gate",
            "a gate's event names a seat",
            |w, v| w.source["asked"]["event"]["notify_parts"] = v,
            seat(),
        ),
        (
            "gate",
            "a gate's summary names a seat",
            |w, v| w.source["notify"] = v,
            json!("seat-a"),
        ),
        (
            "ready",
            "two seats asked",
            |w, v| w.source["asked"]["event"]["notify"] = v,
            json!("seat-a"),
        ),
        (
            "ready",
            "the summary names another",
            |w, v| w.source["notify_parts"] = v,
            other(),
        ),
        (
            "ready",
            "the summary has a name",
            |w, v| {
                w.source.as_object_mut().unwrap().remove("notify_parts");
                w.source["notify"] = v
            },
            json!("seat-a"),
        ),
        (
            "ready",
            "both name another",
            |w, v| {
                w.source["asked"]["event"]["notify_parts"] = v.clone();
                w.source["notify_parts"] = v
            },
            other(),
        ),
        (
            "ready",
            "another ask",
            |w, v| w.source["asked"]["event"]["ask"] = v,
            json!("ask-2"),
        ),
        (
            "ready",
            "the build answers another",
            |w, v| w.side["asked"]["request"]["env"]["seat_parts"] = v,
            other(),
        ),
    ];
    for (purpose, what, change, value) in cases {
        let (f, running) = memory().await;
        let mut w = work(&f, purpose).await;
        change(&mut w, value);
        publish(&f, &w).await;
        let p = f.tick().await;
        assert!(p.flight.is_none(), "{what}");
        assert!(p.stalled.contains_key("builder"), "{what}");
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn an_event_of_the_wrong_version_or_with_a_wrong_asker_is_ignored() {
    let (f, running) = memory().await;
    f.seed().await;
    let before = json!(f.tick().await.builds);
    let mut artifact = f.work("builder", "build", BUILD).await;
    artifact.as_object_mut().unwrap().remove("asked");
    artifact["id"] = json!(FRESH_BUILD);
    let seat = json!({"kind":"worker","role":"impl","repo":"hgl-ai","issue":7});
    for (v, key, value) in [
        (3, "later", json!(1)),
        (1, "notify", json!("seat-a")),
        (1, "notify_parts", seat.clone()),
        (2, "notify", json!("seat-a")),
        (2, "notify_parts", seat),
    ] {
        let mut body = artifact.clone();
        body[key] = value;
        let event = Draft::new("evt.builder.built", body).v(v);
        f.hub("builder").publish(event).await.unwrap();
        assert_eq!(json!(f.tick().await.builds), before, "{v} {key}");
    }
    running.stop().await.unwrap();
}
