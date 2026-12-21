//! Crash boundaries after workspace reservation and before the outcome commits.
use super::*;
use crate::examples::Examples;
use futures::StreamExt;
use hgl_ai_kit::testing::player::Player;
use std::path::Path;

impl Worker {
    pub(crate) fn assert_intake_free(&self) {
        assert!(self.intake.try_lock().is_ok(), "held create blocked intake");
    }

    pub(crate) fn run_cancel(&self, id: &str) -> Cancel {
        self.active.lock().unwrap()[id].0.clone()
    }
}

fn worker(root: &Path) -> Worker {
    let cfg = serde_json::from_value(json!({
        "host":"test-a", "root":root, "contracts":"unused",
        "tree":Path::new("tests/support/tree").canonicalize().unwrap()
    }))
    .unwrap();
    Worker::new(Lane::new(cfg).unwrap())
}

#[tokio::test]
async fn denied_watch_before_commit_keeps_reading_the_run() {
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = crate::cut::Cut::new(p.connect("tester"));
    let name = key("20261218-181501-123456");
    h.deny_watches(&name);
    let read = visible_run(h.as_ref(), &name);
    tokio::pin!(read);
    tokio::select! {
        biased;
        result = &mut read => panic!("settled before the create: {result:?}"),
        _ = h.watch_denied.notified() => {}
    }
    let rev = h
        .doc_create(&name, json!({"status":"queued"}))
        .await
        .unwrap();
    p.clock.advance(chrono::Duration::seconds(1));
    assert_eq!(read.await.unwrap().revision, rev);
}

#[tokio::test]
async fn released_queue_permit_resumes_create_before_the_next_read() {
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = crate::cut::Cut::new(p.connect("tester"));
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path());
    let id = "20261218-181501-123456";
    let writer = w.queues.get(id.into()).acquire_owned().await.unwrap();
    h.deny_watches(&key(id));
    let run = json!({"id":id,"host":"test-a","status":"queued"});
    let queued = w.queue(h.as_ref(), run.clone(), true);
    tokio::pin!(queued);
    tokio::select! {
        biased;
        result = &mut queued => panic!("settled while the writer held the permit: {result:?}"),
        _ = h.watch_denied.notified() => {}
    }
    drop(writer);
    // The hub clock stays fixed. The permit must wake the normal create.
    assert!(!queued.await.unwrap().repeated);
    assert_eq!(get(h.as_ref(), id).await.unwrap().value, run);
}

#[tokio::test]
async fn invalid_binding_stops_recovery_after_a_transient_read() {
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = crate::cut::Cut::new(p.connect("tester"));
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path());
    let name = "doc.tester.request.inconsistent";
    let id = "20261218-181501-123456";
    h.doc_create(
        name,
        json!({"id":"other","submission":{"host":"test-a","id":id}}),
    )
    .await
    .unwrap();
    let known = BTreeSet::new();
    h.fail_next_read(name);
    let error = w
        .restore_binding(h.as_ref(), name, &known, None)
        .await
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<HubError>(),
        Some(HubError::Unreachable { .. })
    ));
    assert_eq!(
        w.restore_binding(h.as_ref(), name, &known, None)
            .await
            .unwrap(),
        Some(())
    );
    assert!(h.doc_get(&key(id)).await.unwrap().is_none());
}

async fn running(p: &Player, h: &dyn Hub, legacy: bool) -> (Value, Summary) {
    let mut ready = p
        .contracts
        .examples("doc.tester.run.v1")
        .unwrap()
        .0
        .into_iter()
        .find(|e| e.file.ends_with("ready-from-built.json"))
        .unwrap()
        .value;
    ready["repo"] = "demo".into();
    ready["about"] = json!({"repo":"demo","issue":12});
    let id = field(&ready, "id").unwrap();
    let mut run = plan::repeat(h, id, &ready);
    run["status"] = "running".into();
    run["taking"] = true.into();
    if !legacy {
        run["tester_owned"] = true.into();
    }
    run["sent_start"] = true.into();
    run["recipe_rev"] = ready["recipe_rev"].clone();
    h.doc_create(&key(id), run.clone()).await.unwrap();
    (run, serde_json::from_value(ready).unwrap())
}

async fn check_ended(p: &Player, h: &dyn Hub, id: &str, root: &Path) {
    let r = get(h, id).await.unwrap().value;
    assert_eq!(r["status"], "not-run");
    assert_eq!(r["not_run_cause"], "ended");
    assert_eq!(r["freed"], true);
    assert_eq!(r["published"], true);
    assert_eq!(
        root.join("free-succeeded").exists(),
        r["tester_owned"] != true
    );
    let messages: Vec<_> = p.hub.stored().iter().map(|m| m.decode().unwrap()).collect();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert_eq!(messages[0].env.kind, "evt.tester.run");
    assert_eq!(messages[0].body["event"], "ended");
    assert_eq!(messages[0].body["passed"], false);
    assert_eq!(messages[1].env.kind, "evt.tester.not_run");
}

#[tokio::test]
async fn lost_cap_result_during_failed_rotation_indexes_evidence_and_keeps_claim() {
    for block_rotation in [true, false] {
        check_lost_cap_result(block_rotation).await;
    }
}

async fn check_lost_cap_result(block_rotation: bool) {
    use crate::{
        driver,
        exec::{Workspace, local::Local},
    };
    use std::os::unix::fs::PermissionsExt;
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = p.connect("tester");
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path());
    let (run, _) = running(&p, h.as_ref(), false).await;
    let id = field(&run, "id").unwrap();
    let dir = w.lane.take(&run).unwrap();
    if block_rotation {
        let blocked = dir.join("artifacts/suite@first");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::write(blocked.join("block"), b"occupied").unwrap();
    }
    let mkdir = |name: &str| {
        let path = dir.join(name);
        std::fs::create_dir_all(&path).unwrap();
        path.display().to_string()
    };
    let ws = Workspace {
        src: mkdir("pack"),
        build: mkdir("out"),
        tmp: mkdir("tmp"),
    };
    mkdir("pack/tests");
    let program = dir.join("pack/tests/check");
    let inline = r#"<testcase name="inline"><failure/></testcase>"#;
    let report = r#"<testcase name="saved"><failure/></testcase>"#;
    std::fs::write(
        &program,
        format!(
            r#"#!/bin/sh
set -eu
if test -f report.xml; then
    echo 'retry log'
else
    echo '<testsuite>{inline}</testsuite>'
    echo '<testsuite>{report}</testsuite>' >report.xml
fi
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut launcher = w.lane.launcher.clone();
    let first_log = dir.join("suite@first.log");
    launcher.before_result = Some(Arc::new(move |file| {
        if first_log.exists() {
            // Lose the retry's proof after cap exits, before the supervisor reads it.
            file.set_len(0).unwrap();
        }
    }));
    let job = lane::Prepared {
        exec: Local { launcher, input_root: dir.clone(), inputs: Default::default(), sdk: Default::default() },
        ws,
        recipe: crate::Recipe::parse("repo='demo'\n[[step]]\nname='suite'\nrun='tests/check'\nparser='junit'\nartifacts=['*.xml']").unwrap(),
        opts: driver::Options { release: true, log_dir: dir.clone(), times: 1, ..Default::default() },
        meta: driver::Meta { id: id.into(), repo: "demo".into(), host: "test-a".into(), ..Default::default() },
    };
    let result = w.execute(h.clone(), &run, job, Cancel::default()).await;
    assert_eq!(
        result.as_ref().unwrap_err().to_string(),
        "test supervision failed"
    );
    assert!(w.lane.launcher.fenced());
    assert!(w.finish(h.as_ref(), id, &result).await.is_err());
    assert_ne!(get(h.as_ref(), id).await.unwrap().value["freed"], true);
    assert!(w.lane.saved_result(&run).unwrap().is_none());
    let status = crate::store::read_status(&dir).unwrap();
    assert!(!status.status.is_final());
    assert!(status.steps[0].first_attempt.is_some());
    assert_eq!(status.steps[0].log_bytes, b"retry log\n".len() as u64);
    assert_eq!(
        status.steps[0].status,
        if block_rotation {
            StepStatus::NotRun
        } else {
            StepStatus::Stopped
        }
    );
    assert!(status.steps[0].start_offset_ms.is_some());
    assert!(status.steps[0].cpu_ms.is_some());
    assert!(status.steps[0].cap_bytes.is_some());
    assert_eq!(status.tests.failures.len(), 2);
    for (failure, expected) in status.tests.failures.iter().zip([inline, report]) {
        let body =
            json!({"step":failure.source, "bytes":format!("{}-{}", failure.start, failure.end)});
        assert_eq!(w.lane.log(id, &body).unwrap(), expected.as_bytes());
    }
    assert!(worker(root.path()).start(h.clone()).await.is_err());
    assert_ne!(get(h.as_ref(), id).await.unwrap().value["freed"], true);
}

#[tokio::test]
async fn closure_wins_over_saved_pass_on_restart_and_background_retry() {
    let examples = Examples::new();
    for restart in [true, false] {
        let p = Player::new(&examples.roots()).unwrap();
        let h = p.connect("tester");
        let root = tempfile::tempdir().unwrap();
        let w = worker(root.path());
        let (run, summary) = running(&p, h.as_ref(), false).await;
        let id = field(&run, "id").unwrap();
        let dir = w.lane.take(&run).unwrap();
        crate::store::write_final(&dir, &summary).unwrap();
        let t = task(&run).unwrap();
        if !restart {
            p.hub.cut(&key(id), 0);
            p.hub.cut(&key(id), 0);
            w.finish_job(h.clone(), id, Ok(summary)).await;
            assert_eq!(
                get(h.as_ref(), id).await.unwrap().value["status"],
                "running"
            );
        }
        h.doc_create(&closed(&t), t).await.unwrap();
        if restart {
            drop(w);
            worker(root.path()).start(h.clone()).await.unwrap();
        } else {
            let writes = h.doc_watch(&key(id)).await.unwrap();
            p.clock.advance(chrono::Duration::seconds(1));
            writes
                .filter(|r| std::future::ready(r.as_ref().unwrap().value["published"] == true))
                .next()
                .await
                .unwrap()
                .unwrap();
        }
        check_ended(&p, h.as_ref(), id, root.path()).await;
        assert_eq!(get(h.as_ref(), id).await.unwrap().value["reason"], "ended");
    }
}

#[tokio::test]
async fn restart_releases_claim_when_owner_died_publishing_index() {
    let examples = Examples::new();
    for legacy in [false, true] {
        let p = Player::new(&examples.roots()).unwrap();
        let h = p.connect("tester");
        let root = tempfile::tempdir().unwrap();
        let (run, _) = running(&p, h.as_ref(), legacy).await;
        let id = field(&run, "id").unwrap();
        worker(root.path()).lane.take(&run).unwrap();
        // Recreate the disk state immediately before rename. Older owners
        // instead left an empty destination after create and before write.
        let index = root.path().join("index").join(id);
        std::fs::rename(&index, index.with_extension("tmp")).unwrap();
        if legacy {
            std::fs::write(&index, []).unwrap();
        }
        worker(root.path()).start(h.clone()).await.unwrap();
        check_ended(&p, h.as_ref(), id, root.path()).await;
    }
}

#[tokio::test]
async fn legacy_release_retry_preserves_the_saved_verdict() {
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = p.connect("tester");
    let root = tempfile::tempdir().unwrap();
    let (run, summary) = running(&p, h.as_ref(), true).await;
    let id = field(&run, "id").unwrap();
    let w = worker(root.path());
    std::fs::write(root.path().join("fail-free"), []).unwrap();
    assert!(w.finish(h.as_ref(), id, &Ok(summary)).await.is_err());
    let saved = get(h.as_ref(), id).await.unwrap().value;
    assert_eq!(saved["status"], "pass");
    assert_ne!(saved["published"], true);
    worker(root.path()).start(h.clone()).await.unwrap();
    let recovered = get(h.as_ref(), id).await.unwrap().value;
    assert!(root.path().join("free-succeeded").exists());
    assert_eq!(recovered["published"], true);
    assert_eq!(recovered["status"], saved["status"]);
    assert_eq!(recovered["steps"], saved["steps"]);
}
