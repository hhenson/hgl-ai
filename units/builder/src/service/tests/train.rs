//! Admission of unit gates, with the keys produced by checkout preparation.
use super::*;
use crate::lane::scripted::{HEAD, MAIN, RESTAGED_TIP, Script, Train, Tree};
use crate::unit::HOME;
use std::fs;

async fn check_pair(
    repo: &str,
    pr: u64,
    first: (&str, Train, Option<u64>),
    second: (Train, u64),
    share: bool,
) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().canonicalize().unwrap();
    let task = dir.join("task");
    let unit = task.join("src/units/alpha");
    fs::create_dir_all(&unit).unwrap();
    fs::write(unit.join("tests.toml"), "").unwrap();
    let script = Arc::new(Script {
        unit: Some("alpha"),
        recipe: format!("repo='{repo}'\nunit='alpha'\n[[step]]\nname='lint'\nrun='true'\n"),
        ..Default::default()
    });
    let checks = dir.join("checks");
    fs::write(&checks, "checks").unwrap();
    let mut cfg: crate::lane::Settings = serde_json::from_value(json!({
        "host":"build-a","root":dir.join("service"),"tree":"unused","checks":checks,
        "toolchain":"fixture","judge_repository":HOME
    }))
    .unwrap();
    cfg.script = Some(script.clone());
    let mut lane = Lane::new(cfg).await.unwrap();
    lane.arch = "x86_64".into();
    let worker = Worker::new(lane);
    let (_, h) = hub();
    let prepare = |id: &str, purpose: &str, train: Train, issue: Option<u64>| {
        let head = if train == Train::Ordinary {
            HEAD
        } else {
            RESTAGED_TIP
        };
        let mut about = json!({"repo":repo,"head":head,"pr":pr});
        if let Some(issue) = issue {
            about["issue"] = issue.into();
        }
        let mut body = json!({"id":id,"repo":repo,"unit":"alpha","head":head,"issue":pr,
            "purpose":purpose,"platform":"linux","arch":"x86_64"});
        let mut env = json!({"id":format!("ask-{id}"),"kind":"req.builder.run","v":2,
            "time":"20261218T163500Z","about":about});
        if purpose == "gate" {
            body["base"] = MAIN.into();
            body["requester"] = "lander".into();
            body["full"] = true.into();
            env["sender"] = "lander".into();
        } else {
            env["sender"] = "bridge.build-a".into();
            env["seat"] = "seat-a".into();
            env["role"] = "implementor".into();
        }
        let asked = json!({"request":{"env":env,"body":body}});
        let bytes = serde_json::to_vec(&asked["request"]).unwrap();
        let message = Message::decode(&bytes, hgl_ai_kit::Place::new("REQ", 1)).unwrap();
        request::check(&message).unwrap();
        let mut r = worker.initial(h.as_ref(), id, asked);
        let place = format!("build-a={repo}={}", issue.unwrap_or(pr));
        *script.tree.lock().unwrap() = Tree {
            checkout: json!({"key":place,"dir":task}),
            list: Some(json!([])),
            ..Default::default()
        };
        *script.train.lock().unwrap() = train;
        let job = worker.lane.prepare(&r, &[], &Cancel::default()).unwrap();
        assert_eq!(job.checkout, head);
        if purpose == "ready" {
            assert_eq!(job.ready_key.is_some(), train == Train::Ordinary);
            r["ready_key"] = json!(job.ready_key);
        }
        r["status"] = "running".into();
        r["fingerprint"] = job.identity.key().into();
        r["work_key"] = job.work_key.into();
        r["tree"] = job.tree.into();
        r["checkout_sha"] = job.checkout.into();
        r["base_sha"] = json!(job.meta.base_sha);
        r["test"] = json!({"release":true});
        fs::create_dir_all(dir.join("service/artifacts").join(id)).unwrap();
        assert!(worker.lane.free(&job.tree_key, id).unwrap());
        r
    };
    let first = prepare(FIRST, first.0, first.1, first.2);
    let second = prepare(SECOND, "gate", second.0, Some(second.1));
    let mut saved = first.clone();
    saved["status"] = "pass".into();
    h.doc_create(&key(FIRST), saved).await.unwrap();
    let early = worker.ready_gate(h.as_ref(), &second).await.unwrap();
    assert_eq!(early.is_some(), first["purpose"] == "ready" && share);
    producers([first, second], share).await;
}

async fn producers([first, second]: [Value; 2], share: bool) {
    assert_eq!(first["tree"], second["tree"]);
    assert_eq!(first["work_key"], second["work_key"]);
    let name = field(&second, "fingerprint").unwrap();
    for running in [false, true] {
        let (_, h) = hub();
        let mut leader = first.clone();
        if !running {
            leader["status"] = "pass".into();
        }
        let rev = h.doc_create(&key(FIRST), leader.clone()).await.unwrap();
        h.doc_create(field(&leader, "fingerprint").unwrap(), json!({"id":FIRST}))
            .await
            .unwrap();
        let cancel = Cancel::default();
        let admission = admit_work(h.as_ref(), &second, name, &cancel);
        tokio::pin!(admission);
        if running && share {
            assert!(admission.as_mut().now_or_never().is_none());
            leader["status"] = "pass".into();
            h.doc_update(&key(FIRST), leader, rev).await.unwrap();
        }
        let answer = if running && !share {
            admission.now_or_never().expect("unexpected wait")
        } else {
            admission.await
        }
        .unwrap();
        if share {
            let (producer, how) = answer.unwrap();
            assert_eq!(producer.id, FIRST);
            assert_eq!(
                how,
                if running {
                    ReuseKind::Attached
                } else {
                    ReuseKind::Pass
                }
            );
        } else {
            assert!(answer.is_none());
        }
        let claim = h.doc_get(name).await.unwrap().unwrap();
        assert_eq!(claim.value["id"], if share { FIRST } else { SECOND });
    }
}

#[tokio::test(start_paused = true)]
async fn only_an_ordinary_gate_can_share_ready_work_outside_home() {
    let staged = Train::Staged(12);
    for (ready, gate, share) in [
        (Train::Ordinary, staged, false),
        (staged, staged, false),
        (Train::Ordinary, Train::Ordinary, true),
    ] {
        check_pair("demo", 12, ("ready", ready, Some(12)), (gate, 12), share).await;
    }
}

#[tokio::test(start_paused = true)]
async fn the_train_producer_must_have_the_same_task_even_at_the_same_tip() {
    let staged = Train::Staged(42);
    for (old, new, share) in [
        (Some(100), 101, false),
        (None, 101, false),
        (Some(100), 100, true),
        (None, 42, true),
    ] {
        check_pair(HOME, 42, ("gate", staged, old), (staged, new), share).await;
    }
}
