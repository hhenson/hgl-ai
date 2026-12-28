#[cfg(feature = "integration")]
#[tokio::test]
async fn task_removal_waits_for_the_landed_artifact_and_survives_restart() {
    use std::{fs, path::Path};
    for task_first in [false, true] {
        let (memory, h) = hub();
        for _ in 0..9 {
            pass_place(&memory);
        }
        let place = tempfile::tempdir().unwrap();
        let root = place.path().canonicalize().unwrap();
        let tree = root.join("tree");
        std::os::unix::fs::symlink(
            Path::new("tests/support/tree").canonicalize().unwrap(),
            &tree,
        )
        .unwrap();
        let cfg:crate::lane::Settings=serde_json::from_value(json!({"host":"host-a","root":root,"tree":tree,"checks":"unused","toolchain":"example"})).unwrap();
        let worker = Worker::new(Lane::new(cfg.clone()).await.unwrap());
        for (id, purpose, issue) in [(FIRST, "gate", 40), (SECOND, "iterate", 12)] {
            let mut item = record(id, "pass");
            item["issue"] = issue.into();
            item["asked"]["request"]["env"]["about"] = json!({"repo":"demo","issue":12,"pr":40});
            item["purpose"] = purpose.into();
            item["published"] = true.into();
            let item = placed(h.as_ref(), item).await;
            h.doc_create(&key(id), item).await.unwrap();
            fs::create_dir_all(root.join("artifacts").join(id)).unwrap();
        }
        let mut artifact = record(THIRD, "running");
        artifact["purpose"] = "artifact".into();
        artifact["landing"] = 12.into();
        let rev = h.doc_create(&key(THIRD), artifact.clone()).await.unwrap();
        let end = ended(h.as_ref(), 9).await;
        let landed = json!({"builds":[THIRD],"landed_seq":9,"landed_evt":end["ended_evt"]});
        let mut parts = [landed, end];
        if task_first {
            parts.reverse();
        }
        for part in parts {
            worker
                .record_landing(h.as_ref(), "demo", 12, part)
                .await
                .unwrap();
            assert!(!root.join("removed").exists());
        }
        artifact["status"] = "not-run".into();
        artifact["published"] = true.into();
        h.doc_update(&key(THIRD), artifact.clone(), rev)
            .await
            .unwrap();
        worker.artifact_ended(h.as_ref(), THIRD).await.unwrap();
        assert!(!root.join("removed").exists());
        let retry = "20261218-163500-4c2a22";
        artifact["id"] = retry.into();
        artifact["retry_of"] = THIRD.into();
        artifact["status"] = "pass".into();
        artifact["reused"] = json!({"from":FIRST,"how":"pass","host":"host-a"});
        artifact["published"] = true.into();
        h.doc_create(&key(retry), artifact).await.unwrap();
        if task_first {
            worker.artifact_ended(h.as_ref(), retry).await.unwrap();
        }
        let restarted = Worker::new(Lane::new(cfg).await.unwrap());
        restarted.reconcile_runs(h.clone()).await.unwrap();
        assert_eq!(
            fs::read_to_string(root.join("removed")).unwrap(),
            "host-a=demo=12\n"
        );
        assert!(root.join("artifacts").join(FIRST).is_dir());
        assert!(!root.join("artifacts").join(SECOND).exists());
        assert_eq!(get(h.as_ref(), FIRST).await.unwrap().value["gone"], true);
        assert_eq!(
            get(h.as_ref(), SECOND).await.unwrap().value["removed"],
            true
        );
    }
}

#[cfg(feature = "integration")]
#[tokio::test]
async fn live_task_end_acknowledges_unpushed_work_and_salvage_completes_cleanup() {
    let examples = crate::integration::examples::Examples::new();
    for (action, decision_first, restart) in [
        ("closed", true, false),
        ("closed", true, true),
        ("landed", true, false),
        ("landed", false, false),
    ] {
        check_salvage(
            Contracts::open(&examples.roots()).unwrap(),
            action,
            decision_first,
            restart,
        )
        .await;
    }
}

#[cfg(feature = "integration")]
#[tokio::test]
async fn task_end_cleans_up_the_gate_even_if_the_build_finishes_during_cancellation() {
    use std::{fs, path::Path};
    for (action, status) in [("closed", "pass"), ("landed", "fail")] {
        let (memory, h) = hub();
        if action == "closed" {
            ended_once((&memory, h.as_ref()), ("demo", 12)).await;
        }
        let place = tempfile::tempdir().unwrap();
        let root = place.path().canonicalize().unwrap();
        let tree = root.join("tree");
        std::os::unix::fs::symlink(
            Path::new("tests/support/tree").canonicalize().unwrap(),
            &tree,
        )
        .unwrap();
        let cfg = serde_json::from_value(json!({"host":"host-a","root":root,"tree":tree,"checks":"unused","toolchain":"example"})).unwrap();
        let worker = Worker::new(Lane::new(cfg).await.unwrap());
        let mut gate = record(FIRST, "running");
        gate["purpose"] = "gate".into();
        gate["started_at"] = "20261201T120000Z".into();
        gate["issue"] = 40.into();
        gate["asked"]["request"]["env"]["about"] = json!({"repo":"demo","issue":12,"pr":40});
        let mut other = gate.clone();
        other["id"] = SECOND.into();
        other["status"] = "pass".into();
        other["asked"]["request"]["env"]["about"] = json!({"repo":"demo","pr":40});
        assert_eq!(task_issue(&other), Some(40));
        h.doc_create(&key(SECOND), other).await.unwrap();
        gate = placed(h.as_ref(), gate).await;
        let rev = h.doc_create(&key(FIRST), gate.clone()).await.unwrap();
        fs::create_dir_all(root.join("artifacts").join(FIRST)).unwrap();
        let cancel = Cancel::default();
        worker
            .active
            .lock()
            .unwrap()
            .insert(FIRST.into(), cancel.clone());
        let at = (&memory, h.as_ref());
        let next = if action == "closed" { 2 } else { 1 };
        let message = decided(at, action, ("demo", 12), next).await;
        if action == "landed" {
            let evt = h.stream_state("evt.coordinator.decision").await.unwrap();
            let landed = json!({"builds":[],"landed_seq":1,"landed_evt":evt.created});
            worker
                .record_landing(h.as_ref(), "demo", 12, landed)
                .await
                .unwrap();
        }
        let cleanup = worker.handle(h.clone(), &message);
        tokio::pin!(cleanup);
        assert!(cleanup.as_mut().now_or_never().is_none());
        assert!(cancel.is_cancelled());
        gate["status"] = status.into();
        h.doc_update(&key(FIRST), gate, rev).await.unwrap();
        cleanup.await.unwrap();
        assert_eq!(
            fs::read_to_string(root.join("removed")).unwrap(),
            "host-a=demo=12\n"
        );
        assert_ne!(get(h.as_ref(), SECOND).await.unwrap().value["gone"], true);
        assert!(!root.join("artifacts").join(FIRST).exists());
        assert_eq!(get(h.as_ref(), FIRST).await.unwrap().value["gone"], true);
        let why = worker.end(h.as_ref(), FIRST).await.unwrap_err().to_string();
        assert!(why.starts_with("already built"), "{why}");
    }
}
