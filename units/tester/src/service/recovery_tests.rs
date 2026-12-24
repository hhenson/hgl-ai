//! Crash boundaries after workspace reservation and before the outcome commits.
use super::closing::closed;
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
        "host":"test-a", "root":root,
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
    running_for(p, h, legacy, "demo").await
}

async fn running_for(p: &Player, h: &dyn Hub, legacy: bool, repo: &str) -> (Value, Summary) {
    let mut ready = p
        .contracts
        .examples("doc.tester.run.v1")
        .unwrap()
        .0
        .into_iter()
        .find(|e| e.file.ends_with("ready-from-built.json"))
        .unwrap()
        .value;
    ready["repo"] = repo.into();
    ready["about"] = json!({"repo":repo,"issue":12});
    let id = field(&ready, "id").unwrap();
    let mut run = plan::repeat(h, "test-a", id, &ready);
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
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert_eq!(messages[0].env.kind, "evt.tester.not_run");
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
    let marks = mkdir("marks");
    let mark = format!("{marks}/mark");
    let report = r#"<testcase name="saved"><failure/></testcase>"#;
    std::fs::write(
        &program,
        format!(
            r#"#!/bin/sh
set -eu
if ! mkdir "{mark}" 2>/dev/null; then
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
    launcher.marks.push(marks.into());
    let first_log = dir.join("suite@first.log");
    launcher.before_result = Some(Arc::new(move |file| {
        if first_log.exists() {
            // Lose the retry's proof after cap exits, before the supervisor reads it.
            file.set_len(0).unwrap();
        }
    }));
    let job = lane::Prepared {
        exec: Local { launcher, input_root: dir.clone(), inputs: Default::default(), sdk: Default::default(), rustup_home: None, states: Default::default() },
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
async fn restart_ends_a_run_whose_saved_summary_is_unreadable() {
    let examples = Examples::new();
    let unknown = br#"{"status":"password=fixture"}"#;
    for saved in [
        Some(&b""[..]),
        Some(&b"{\"v\":1,"[..]),
        Some(&unknown[..]),
        None,
    ] {
        let p = Player::new(&examples.roots()).unwrap();
        let h = p.connect("tester");
        let root = tempfile::tempdir().unwrap();
        let (run, summary) = running(&p, h.as_ref(), false).await;
        let id = field(&run, "id").unwrap();
        let dir = worker(root.path()).lane.take(&run).unwrap();
        crate::store::write_final(&dir, &summary).unwrap();
        if let Some(bytes) = saved {
            std::fs::write(dir.join(crate::store::SUMMARY_FILE), bytes).unwrap();
        }
        worker(root.path()).start(h.clone()).await.unwrap();
        if saved.is_some() {
            check_ended(&p, h.as_ref(), id, root.path()).await;
            let r = get(h.as_ref(), id).await.unwrap().value;
            assert_eq!(r["reason"], "tester restarted");
        } else {
            let r = get(h.as_ref(), id).await.unwrap().value;
            assert_eq!(r["status"], "pass");
            assert_eq!(r["published"], true);
        }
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
async fn a_started_run_that_did_not_run_ends_once_across_recovery() {
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = p.connect("tester");
    let root = tempfile::tempdir().unwrap();
    let (run, _) = running(&p, h.as_ref(), false).await;
    let id = field(&run, "id").unwrap();
    let w = worker(root.path());
    p.hub.cut("evt.tester.not_run", 0);
    let ended = Err(anyhow::anyhow!("ended"));
    assert!(w.finish(h.as_ref(), id, &ended).await.is_err());
    assert!(p.hub.stored().is_empty());
    for _ in 0..2 {
        worker(root.path()).start(h.clone()).await.unwrap();
        check_ended(&p, h.as_ref(), id, root.path()).await;
    }
}

#[tokio::test]
async fn a_retry_whose_result_is_owed_names_both_earlier_runs_after_a_restart() {
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = p.connect("tester");
    let root = tempfile::tempdir().unwrap();
    let (run, _) = running(&p, h.as_ref(), false).await;
    let id = field(&run, "id").unwrap();
    let (first, fresh) = ("20261218-181501-aaaaaa", "20261218-181502-bbbbbb");
    amend(h.as_ref(), id, |r| {
        r["replaces"] = first.into();
        r["retry_of"] = fresh.into();
        Ok(true)
    })
    .await
    .unwrap();
    let w = worker(root.path());
    p.hub.cut("evt.tester.not_run", 0);
    let ended = Err(anyhow::anyhow!("ended"));
    assert!(w.finish(h.as_ref(), id, &ended).await.is_err());
    assert!(p.hub.stored().is_empty());
    for _ in 0..2 {
        worker(root.path()).start(h.clone()).await.unwrap();
        check_ended(&p, h.as_ref(), id, root.path()).await;
        let sent = p.hub.stored()[0].decode().unwrap();
        assert_eq!(sent.body["replaces"], first);
        assert_eq!(sent.body["retry_of"], fresh);
    }
}

/// hgl-ai#3245: a packed recipe that does not parse is a run that is not run, and
/// the parser quotes the line it refuses, with its values. Others are told the
/// place only.
#[tokio::test]
async fn a_recipe_that_does_not_parse_is_told_by_its_place_only() {
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = p.connect("tester");
    let root = tempfile::tempdir().unwrap();
    let (run, _) = running(&p, h.as_ref(), false).await;
    let id = field(&run, "id").unwrap();
    let w = worker(root.path());
    let text = "repo='demo'\n[env]\nSERVICE_URL='private-value' oops\n";
    let refused = crate::Recipe::parse(text).unwrap_err();
    assert!(refused.to_string().contains("private-value"));
    w.finish(h.as_ref(), id, &Err(refused.into()))
        .await
        .unwrap();
    let saved = get(h.as_ref(), id).await.unwrap().value;
    assert_eq!(saved["status"], "not-run");
    let reason = saved["reason"].as_str().unwrap();
    assert!(
        reason.starts_with("TOML parse error at line 3, column "),
        "{reason}"
    );
    assert!(!saved.to_string().contains("private-value"), "{saved}");
    let events: Vec<_> = p.hub.stored().iter().map(|m| m.decode().unwrap()).collect();
    let [event] = events.as_slice() else {
        panic!("{events:?}")
    };
    assert_eq!(event.env.kind, "evt.tester.not_run");
    assert_eq!(event.body["reason"], reason);
    assert!(!event.body.to_string().contains("private-value"));
    // A refusal that carries such an error is told the same way.
    let refused = crate::Recipe::parse(text).unwrap_err();
    let refusal = refusal(refused.into());
    assert!(refusal.is::<Refusal>());
    assert!(!refusal.to_string().contains("private-value"), "{refusal}");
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

#[tokio::test]
async fn legacy_cleanup_retries_lock_contention_but_respects_a_new_owner() {
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = p.connect("tester");
    let root = tempfile::tempdir().unwrap();
    let (run, summary) = running(&p, h.as_ref(), true).await;
    let id = field(&run, "id").unwrap();
    let w = worker(root.path());
    let refuse = |error: &str| {
        std::fs::write(
            root.path().join("fail-free.reply"),
            json!({"code":"in-use","error":error}).to_string(),
        )
        .unwrap();
    };
    refuse("another command holds the place lock");
    assert!(w.finish(h.as_ref(), id, &Ok(summary)).await.is_err());
    // An unrelated sanitized key cannot stand in for test-a=demo=12.
    refuse("build 20261219-085000-4c2a19 has test-a=[redacted]");
    assert!(w.recover(h.as_ref(), id).await.is_err());
    let saved = get(h.as_ref(), id).await.unwrap().value;
    assert_ne!(saved["freed"], true);
    assert_ne!(saved["published"], true);

    // Another user acquired the checkout after the release, before the
    // tester could record freed. Losing that update must also be replayable.
    refuse(r#"{"build":"20261219-085000-4c2a19","kind":"build"} has test-a=demo=12"#);
    p.hub.cut(&key(id), 0);
    assert!(w.recover(h.as_ref(), id).await.is_err());
    refuse("build 20261219-085000-4c2a19 has the tree");
    worker(root.path()).start(h.clone()).await.unwrap();
    let recovered = get(h.as_ref(), id).await.unwrap().value;
    assert_eq!(recovered["freed"], true);
    assert_eq!(recovered["published"], true);
    assert_eq!(recovered["status"], "pass");
    assert!(!root.path().join("free-succeeded").exists());
}

#[tokio::test]
async fn legacy_release_recognizes_a_redacted_owner_after_a_lost_freed_write() {
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = p.connect("tester");
    let root = tempfile::tempdir().unwrap();
    let (run, summary) = running_for(&p, h.as_ref(), true, "seed").await;
    let id = field(&run, "id").unwrap();
    let w = worker(root.path());
    // Commit the verdict and release the tree, then lose the freed flag.
    p.hub.cut(&key(id), 1);
    assert!(w.finish(h.as_ref(), id, &Ok(summary)).await.is_err());
    assert!(root.path().join("free-succeeded").is_file());
    let saved = get(h.as_ref(), id).await.unwrap().value;
    assert_eq!(saved["status"], "pass");
    assert_ne!(saved["freed"], true);
    assert_ne!(saved["published"], true);

    // Actual tree free diagnostic for test-a=seed=12 after a build takes it.
    let error =
        r#"{\"build\":\"20261219-085000-4c2a19\",\"kind\":\"build\"} has test-a=[redacted]"#;
    std::fs::write(
        root.path().join("fail-free.reply"),
        json!({"code":"in-use","error":error}).to_string(),
    )
    .unwrap();
    worker(root.path()).start(h.clone()).await.unwrap();
    let recovered = get(h.as_ref(), id).await.unwrap().value;
    assert_eq!(recovered["freed"], true);
    assert_eq!(recovered["published"], true);
    assert_eq!(recovered["steps"], saved["steps"]);
    assert_eq!(
        p.hub
            .stored()
            .iter()
            .filter(|m| m.decode().unwrap().env.kind == "evt.tester.verdict")
            .count(),
        1
    );
}

fn closure(p: &Player) -> Message {
    let mut close = p
        .contracts
        .examples("evt.coordinator.decision.v2")
        .unwrap()
        .0
        .into_iter()
        .find(|e| e.file.ends_with("assign.json"))
        .unwrap()
        .value;
    close["env"]["about"] = json!({"repo":"demo","issue":12});
    close["body"]["action"] = "closed".into();
    Message::decode(
        &serde_json::to_vec(&close).unwrap(),
        hgl_ai_kit::Place::new("examples", 1),
    )
    .unwrap()
}

#[tokio::test]
async fn task_cleanup_removes_read_only_output_before_replaying_gone() {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = p.connect("tester");
    let root = tempfile::tempdir().unwrap();
    let (run, summary) = running(&p, h.as_ref(), false).await;
    let id = field(&run, "id").unwrap();
    let w = worker(root.path());
    let dir = w.lane.take(&run).unwrap();
    let outside = root.path().join("other");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("keep"), []).unwrap();
    // Go beyond the bounded descriptor stack and exercise its second pass.
    let packed = dir.join("work/packed").join("level/".repeat(36));
    fs::create_dir_all(&packed).unwrap();
    fs::write(packed.join("case"), []).unwrap();
    symlink(&outside, packed.join("link")).unwrap();
    for path in [&packed, &outside] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o555)).unwrap();
    }
    w.finish(h.as_ref(), id, &Ok(summary)).await.unwrap();
    let close = closure(&p);
    p.hub.cut(&key(id), 1);
    assert!(w.handle(h.as_ref(), &close).await.is_err());
    assert!(!dir.exists());
    assert_ne!(get(h.as_ref(), id).await.unwrap().value["gone"], true);
    worker(root.path())
        .handle(h.as_ref(), &close)
        .await
        .unwrap();
    assert_eq!(get(h.as_ref(), id).await.unwrap().value["gone"], true);
    assert!(outside.join("keep").is_file());
    assert_eq!(
        fs::metadata(&outside).unwrap().permissions().mode() & 0o777,
        0o555
    );
    fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
}

#[tokio::test]
async fn legacy_cleanup_reclaims_only_task_runs_before_dropping_indexes() {
    use std::fs;
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = p.connect("tester");
    let root = tempfile::tempdir().unwrap();
    let (run, summary) = running(&p, h.as_ref(), true).await;
    let id = field(&run, "id").unwrap();
    let mut w = worker(root.path());
    let tree = root.path().join("tree");
    fs::copy("tests/support/tree", &tree).unwrap();
    Arc::get_mut(&mut w.lane).unwrap().cfg.tree = Some(tree);
    let primary = root.path().canonicalize().unwrap().join("primary");
    let legacy = primary.join("runs").join(id);
    let interrupted = "20261219-085000-4c2a18";
    let unindexed = primary.join("runs").join(interrupted);
    let other = primary.join("runs/20261219-085000-4c2a19");
    let gate = root.path().canonicalize().unwrap().join("gate");
    let gate_run = gate.join("runs").join(id);
    for path in [&legacy, &unindexed, &other, &primary.join("src"), &gate_run] {
        fs::create_dir_all(path).unwrap();
        fs::write(path.join("file"), []).unwrap();
    }
    let index = root.path().join("index").join(id);
    fs::create_dir(index.parent().unwrap()).unwrap();
    fs::write(&index, serde_json::to_vec(&legacy).unwrap()).unwrap();
    w.finish(h.as_ref(), id, &Ok(summary)).await.unwrap();
    // A legacy worker could die after mkdir but before publishing the index.
    let mut pending = run.clone();
    pending["id"] = interrupted.into();
    h.doc_create(&key(interrupted), pending).await.unwrap();
    let close = closure(&p);
    // An unavailable listing cannot authorize discarding the index.
    assert!(w.handle(h.as_ref(), &close).await.is_err());
    assert!(index.is_file());
    assert_ne!(get(h.as_ref(), id).await.unwrap().value["gone"], true);
    fs::write(root.path().join("listing"), json!([
        {"host":"test-a","key":"test-a=demo=12=gate","kind":"gate","task":task(&run),"path":gate},
        {"host":"test-a","key":"test-a=demo=12","kind":"task","task":task(&run),"path":primary}
    ]).to_string()).unwrap();
    // A runs link must not redirect deletion into the gate.
    fs::rename(primary.join("runs"), primary.join("held")).unwrap();
    std::os::unix::fs::symlink(gate.join("runs"), primary.join("runs")).unwrap();
    assert!(w.handle(h.as_ref(), &close).await.is_err());
    assert!(index.is_file());
    assert!(gate_run.join("file").is_file());
    fs::remove_file(primary.join("runs")).unwrap();
    fs::rename(primary.join("held"), primary.join("runs")).unwrap();
    w.handle(h.as_ref(), &close).await.unwrap();
    assert!(!legacy.exists());
    assert!(!unindexed.exists());
    assert!(!index.exists());
    assert_eq!(get(h.as_ref(), id).await.unwrap().value["gone"], true);
    assert!(other.join("file").is_file());
    assert!(primary.join("src/file").is_file());
    assert!(gate_run.join("file").is_file());
}

#[tokio::test]
async fn an_outcome_that_lost_the_race_publishes_the_one_that_won() {
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = p.connect("tester");
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path());
    let (run, summary) = running(&p, h.as_ref(), false).await;
    let id = field(&run, "id").unwrap();
    let cut = crate::cut::Cut::new(h.clone());
    cut.compete(&key(id), 0, |r| {
        r["status"] = "not-run".into();
        r["reason"] = "ended".into();
        r["not_run_cause"] = "ended".into();
    });
    w.finish(cut.as_ref(), id, &Ok(summary)).await.unwrap();
    assert!(cut.competed());
    check_ended(&p, h.as_ref(), id, root.path()).await;
    let saved = get(h.as_ref(), id).await.unwrap().value;
    assert_eq!(saved["steps"], json!([]));
    let rates = crate::flakes::rates(vec![saved], h.clock().now()).unwrap();
    assert_eq!(rates, json!({}));
}

#[tokio::test]
async fn closure_converges_with_publication_and_answers_logs_from_its_tombstone() {
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = p.connect("tester");
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path());
    let (run, summary) = running(&p, h.as_ref(), false).await;
    let id = field(&run, "id").unwrap();
    let dir = w.lane.take(&run).unwrap();
    crate::store::write_final(&dir, &summary).unwrap();
    w.finish(h.as_ref(), id, &Ok(summary)).await.unwrap();
    let mut log = p
        .contracts
        .examples("req.tester.log.v1")
        .unwrap()
        .0
        .into_iter()
        .find(|e| e.file.ends_with("step.json"))
        .unwrap()
        .value;
    log["body"]["id"] = id.into();
    let log = Message::decode(
        &serde_json::to_vec(&log).unwrap(),
        hgl_ai_kit::Place::new("examples", 1),
    )
    .unwrap();
    // Missing output alone is no closure.
    let held = dir.with_extension("held");
    std::fs::rename(&dir, &held).unwrap();
    assert!(w.request(h.as_ref(), &log).await.is_err());
    std::fs::rename(&held, &dir).unwrap();

    // The output is gone, and the write that says so is lost.
    let close = closure(&p);
    p.hub.cut(&key(id), 1);
    assert!(w.handle(h.as_ref(), &close).await.is_err());
    assert!(!dir.exists());
    assert_ne!(get(h.as_ref(), id).await.unwrap().value["gone"], true);
    let gone = json!({"gone":"with-task","task":task(&run)});
    let reply = w.request(h.as_ref(), &log).await.unwrap();
    assert_eq!(reply.value.as_ref(), Some(&gone));

    // Another writer marks a flag while the closure is repeated.
    let cut = crate::cut::Cut::new(h.clone());
    cut.compete(&key(id), 0, |r| r["sent_end"] = "rival".into());
    w.handle(cut.as_ref(), &close).await.unwrap();
    assert!(cut.competed());
    let saved = get(h.as_ref(), id).await.unwrap().value;
    assert_eq!(saved["gone"], true);
    assert_eq!(saved["sent_end"], "rival");
    assert_eq!(saved["status"], "pass");
    assert_eq!(w.request(h.as_ref(), &log).await.unwrap(), reply);
}

/// hgl-ai#3206: the closure stopped with a part of the output removed.
#[tokio::test]
async fn a_log_that_a_closure_removed_in_part_is_gone_and_a_wrong_request_is_still_told() {
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = p.connect("tester");
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path());
    let (run, mut summary) = running(&p, h.as_ref(), false).await;
    let id = field(&run, "id").unwrap();
    let dir = w.lane.take(&run).unwrap();
    summary.steps = ["first", "second"]
        .map(|name| {
            let mut row = crate::build::StepSummary::new(name, crate::build::StepStatus::Pass);
            row.log = Some(format!("{name}.log"));
            std::fs::write(dir.join(format!("{name}.log")), name).unwrap();
            row
        })
        .into();
    crate::store::write_final(&dir, &summary).unwrap();
    let example = p
        .contracts
        .examples("req.tester.log.v1")
        .unwrap()
        .0
        .into_iter()
        .find(|e| e.file.ends_with("step.json"))
        .unwrap()
        .value;
    let ask = async |step: &str, bytes: Option<&str>| {
        let mut log = example.clone();
        log["body"] = json!({"id":id,"step":step});
        if let Some(bytes) = bytes {
            log["body"]["bytes"] = bytes.into();
        }
        let place = hgl_ai_kit::Place::new("examples", 1);
        let log = Message::decode(&serde_json::to_vec(&log).unwrap(), place).unwrap();
        w.request(h.as_ref(), &log).await
    };
    let t = task(&run).unwrap();
    let gone = Reply::value(json!({"gone":"with-task","task":t}));

    // A lost log alone is no closure.
    std::fs::remove_file(dir.join("first.log")).unwrap();
    assert!(ask("first", None).await.is_err());
    h.doc_create(&closed(&t), t.clone()).await.unwrap();
    assert_eq!(ask("first", None).await.unwrap(), gone);
    // What is left is still served, and tells a wrong request.
    let left = ask("second", None).await.unwrap().value.unwrap();
    assert!(left["data"].is_string(), "{left}");
    for step in ["first", "second"] {
        assert!(ask(step, Some("wrong")).await.is_err());
    }
    let e = ask("third", None).await.unwrap_err();
    assert!(e.is::<crate::log::NoStep>(), "{e}");
    let e = ask("artifacts/first/other.xml", None).await.unwrap_err();
    assert!(!e.is::<crate::log::Gone>(), "{e}");

    let status = dir.join(crate::store::STATUS_FILE);
    let saved = std::fs::read(&status).unwrap();
    // One that is there and cannot be read was not removed.
    std::fs::write(&status, "{").unwrap();
    assert!(ask("second", None).await.is_err());
    // A long one is read through its index.
    std::fs::write(&status, vec![b' '; crate::log::MAX_STATUS as usize + 1]).unwrap();
    assert_eq!(ask("second", None).await.unwrap(), gone);
    std::fs::write(&status, saved).unwrap();
    assert!(ask("second", None).await.is_ok());
    std::fs::remove_file(&status).unwrap();
    assert!(dir.exists());
    assert_eq!(ask("second", None).await.unwrap(), gone);
}

/// Make `run` one that an event started for `purpose`. No seat asks for it.
fn planned_for(run: &mut Value, purpose: &str) {
    run["purpose"] = purpose.into();
    run.as_object_mut().unwrap().remove("notify");
    let source = match purpose {
        "nightly" => "evt.scheduler.tick",
        _ => "evt.builder.built",
    };
    run["asked"] = json!({"event":{"kind":source,"purpose":purpose,"build":run["build"],
        "unit":run["unit"],"worktree_trigger":run["worktree_trigger"]}});
}

#[tokio::test]
async fn closing_an_issue_leaves_runs_that_only_share_its_number_or_origin() {
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = p.connect("tester");
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path());
    let (own, summary) = running(&p, h.as_ref(), false).await;
    let mut runs = vec![(own.clone(), true)];
    for (n, purpose, about) in [
        (1, "gate", json!({"repo":"demo","pr":12})),
        (2, "artifact", json!({"repo":"demo","issue":12,"pr":34})),
        (3, "release", json!({"repo":"demo","issue":12})),
        (4, "nightly", json!({"repo":"demo","issue":12})),
    ] {
        let mut run = own.clone();
        run["id"] = format!("20261218-111111-00000{n}").into();
        run["about"] = about;
        planned_for(&mut run, purpose);
        h.doc_create(&key(field(&run, "id").unwrap()), run.clone())
            .await
            .unwrap();
        runs.push((run, false));
    }
    let mut dirs = Vec::new();
    for (run, _) in &runs {
        let mut summary = summary.clone();
        summary.id = field(run, "id").unwrap().into();
        dirs.push(w.lane.take(run).unwrap());
        w.finish(h.as_ref(), &summary.id.clone(), &Ok(summary))
            .await
            .unwrap();
    }
    w.handle(h.as_ref(), &closure(&p)).await.unwrap();
    for ((run, bound), dir) in runs.iter().zip(dirs) {
        let id = field(run, "id").unwrap();
        let saved = get(h.as_ref(), id).await.unwrap().value;
        assert_eq!(saved["status"], "pass");
        assert_eq!(saved["gone"] == true, *bound, "{saved}");
        assert_eq!(dir.exists(), !bound, "{saved}");
        let ended: Vec<_> = p
            .hub
            .stored()
            .iter()
            .map(|m| m.decode().unwrap())
            .filter(|m| m.env.kind == "evt.tester.run" && m.body["run"] == id)
            .collect();
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].body["task"].is_object(), *bound, "{saved}");
        // hgl-ai#3215: the envelope puts no shared run on the issue either.
        let about = ended[0].env.about.as_ref().unwrap();
        assert_eq!(about.issue.is_some(), *bound, "{saved}");
        assert_eq!(about.repo.as_deref(), Some("demo"));
    }
}

/// hgl-ai#3215: the envelopes of an artifact, release or nightly run carry no
/// issue, whatever its build or request names. (`lane::shared` keeps a custom
/// request for the same artifact on its own issue.)
#[tokio::test]
async fn shared_runs_start_on_no_issue() {
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let h = p.connect("tester");
    let (own, _) = running(&p, h.as_ref(), false).await;
    for (n, purpose, issue) in [
        (1, "artifact", None),
        (2, "release", None),
        (3, "nightly", None),
        (4, "gate", Some(12)),
    ] {
        let mut run = own.clone();
        let id = format!("20261218-111111-00000{n}");
        run["id"] = id.clone().into();
        run["about"] = json!({"repo":"demo","issue":12,"pr":34});
        planned_for(&mut run, purpose);
        publish::started(h.as_ref(), &run).await.unwrap();
        let sent: Vec<_> = p
            .hub
            .stored()
            .iter()
            .map(|m| m.decode().unwrap())
            .filter(|m| m.env.kind == "evt.tester.run" && m.body["run"] == id)
            .collect();
        let [started] = sent.as_slice() else {
            panic!("{sent:?}")
        };
        let about = started.env.about.as_ref().unwrap();
        assert_eq!(about.issue, issue, "{purpose}: {about:?}");
        assert_eq!(about.repo.as_deref(), Some("demo"));
        assert_eq!(about.pr, Some(34));
        assert_eq!(about.head.as_deref(), run["head"].as_str());
        assert_eq!(started.body["task"].is_object(), issue.is_some());
    }
}

/// hgl-ai#3196: the reasons of the steps carried the path of a log to every reader.
#[tokio::test]
async fn a_step_log_that_cannot_be_made_is_told_without_its_path() {
    let examples = Examples::new();
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().canonicalize().unwrap().join("tester root");
    let link = dir.path().join("link");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    for (status, step) in [
        (BuildStatus::NotRun, StepStatus::NotRun),
        (BuildStatus::Fail, StepStatus::Fail),
    ] {
        let p = Player::new(&examples.roots()).unwrap();
        let h = p.connect("tester");
        let (run, mut summary) = running(&p, h.as_ref(), false).await;
        let id = field(&run, "id").unwrap();
        // The run's directory has the root's real name, not the one that is set.
        let why = |root: &Path| Some(format!("{}: denied", root.join("logs/a.log").display()));
        summary.status = status;
        summary.steps[0].status = step;
        summary.steps[0].reason = why(&real);
        summary.steps[0].first_attempt = Some(Box::new(crate::build::FailedAttempt {
            exit: Some(1),
            reason: why(&link),
            wall_ms: 1,
            log_bytes: 0,
            errors: 0,
            warnings: 0,
            artifacts: vec![],
        }));
        let (set, named) = (link.display(), real.display());
        summary.tests.failures = vec![crate::build::TestFailure {
            step: summary.steps[0].name.clone(),
            name: "t".into(),
            message: format!("cc -I{set}/a -I{named}/b {set} {set}/c https://forge.example/x"),
            start: 0,
            end: 0,
            source: None,
        }];
        let w = worker(&link);
        w.finish(h.as_ref(), id, &Ok(summary)).await.unwrap();
        let saved = get(h.as_ref(), id).await.unwrap().value;
        let row = &saved["steps"][0];
        assert_eq!(row["reason"], "[path]/logs/a.log: denied");
        assert_eq!(row["first_attempt"]["reason"], "[path]/logs/a.log: denied");
        assert_eq!(
            saved["tests"]["failures"][0]["message"],
            "cc -I[path]/a -I[path]/b [path] [path]/c https://forge.example/x"
        );
        let mut told = vec![saved.to_string()];
        for m in p.hub.stored() {
            told.push(String::from_utf8(m.bytes.clone()).unwrap());
        }
        assert!(told.len() > 1);
        for text in told {
            assert!(!text.contains("tester root"), "{text}");
            assert!(!text.contains(dir.path().to_str().unwrap()), "{text}");
        }
    }
}

/// hgl-ai#3196: no prune finds the lock file of a run whose directory is gone.
#[tokio::test]
async fn a_start_removes_the_lock_files_that_nobody_holds() {
    let examples = Examples::new();
    let p = Player::new(&examples.roots()).unwrap();
    let root = tempfile::tempdir().unwrap();
    let (left, held) = ("20261218-172233-9c04ee", "20261218-172234-9c04ee");
    let other = crate::live::Live::new(&root.path().join("logs"));
    let _held = other.register(held, 1).unwrap();
    std::fs::write(other.dir().join(left), b"pid 1\n").unwrap();
    worker(root.path())
        .start(p.connect("tester"))
        .await
        .unwrap();
    assert!(!other.dir().join(left).exists());
    assert!(other.dir().join(held).is_file());
}

#[test]
fn a_local_log_line_names_its_file_and_holds_no_secret() {
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path());
    let recipe = "repo='password=fixture'\n[[step]]\nname='unit'\nrun='tests/check'\n";
    let refused = crate::Recipe::parse(recipe).unwrap_err();
    assert!(refused.to_string().contains("fixture"));
    let long = "x".repeat(4000);
    let file = root.path().join("index/a").display().to_string();
    let e = anyhow::Error::from(refused).context(format!("cannot read {file}: {long}\n"));
    let (error, cause) = w.logged(&e);
    assert!(
        error.starts_with("cannot read [root]/index/a: x"),
        "{error}"
    );
    assert!(cause.contains("[redacted]"), "{cause}");
    for line in [error, cause] {
        assert!(line.len() <= HUB_MESSAGE && !line.contains("fixture") && !line.contains('\n'));
    }
    // What another host is told names no path of this one.
    let told = w.shared(&format!("cannot read {file}: gone"), HUB_MESSAGE);
    assert_eq!(told, "cannot read [path]/index/a: gone");
    // A value whose name tells nothing, in a line that the parser quotes.
    let refused = || crate::Recipe::parse("repo='demo'\nenv={A='plain' B='b'}\n").unwrap_err();
    assert!(refused().to_string().contains("plain"));
    let place = "TOML parse error at line 2, column ";
    let (error, cause) = w.logged(&refused().into());
    assert!(error.starts_with(place) && error == cause, "{error}");
    let (error, cause) = w.logged(&anyhow::Error::from(refused()).context("unusable recipe"));
    assert_eq!(error, "unusable recipe");
    assert!(
        cause.starts_with(place) && !cause.contains("plain"),
        "{cause}"
    );
}
