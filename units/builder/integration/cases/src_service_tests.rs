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
        let why = worker
            .end(h.as_ref(), FIRST, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(why.starts_with("already built"), "{why}");
    }
}

/// hgl-ai#7349: the one command for all left places of a host, over a real checkout with a
/// commit that is on no remote. This tree keeps what is not on the forge as a Git bundle.
#[cfg(feature = "integration")]
#[tokio::test]
async fn the_command_for_all_left_places_saves_a_commit_that_was_not_pushed() {
    use std::{fs, os::unix::fs::PermissionsExt as _, path::Path, process::Command};
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let git = |dir: &Path, args: &[&str]| {
        let run = Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(run.status.success(), "{args:?}: {run:?}");
        String::from_utf8(run.stdout).unwrap().trim().to_owned()
    };
    git(&root, &["init", "--bare", "forge"]);
    git(&root, &["clone", "forge", "demo-12"]);
    let place = root.join("demo-12");
    git(&place, &["commit", "--allow-empty", "-m", "pushed"]);
    git(&place, &["push", "origin", "HEAD:refs/heads/main"]);
    fs::write(place.join("work"), "of a turn").unwrap();
    git(&place, &["add", "work"]);
    git(&place, &["commit", "-m", "not pushed"]);
    let commit = git(&place, &["rev-parse", "HEAD"]);

    let row = json!({"key":"host-a=demo=12","kind":"task","host":"host-a","path":place,
        "task":{"repo":"demo","issue":12},"created_at":"20261228T090000Z","life":0});
    fs::write(root.join("row.json"), row.to_string()).unwrap();
    let tree = root.join("tree");
    fs::write(
        &tree,
        r#"#!/bin/sh
set -eu
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
root=${0%/*}
case "$1" in
  list) if [ -d "$root/demo-12" ]; then printf '[%s]\n' "$(cat "$root/row.json")"; else echo '[]'; fi ;;
  remove)
    [ "$2 $3 $4 $6 $7 $8" = "host-a=demo=12 --salvage --id --life 0 --json" ] || exit 2
    git -C "$root/demo-12" bundle create "$root/$5.bundle" HEAD --not --remotes=origin >&2
    rm -r "$root/demo-12"
    printf '{"key":"%s","marked":true,"salvage":"%s"}\n' "$2" "$root/$5.bundle" ;;
  *) exit 2 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&tree, fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = serde_json::from_value(json!({"host":"host-a","root":root,"tree":tree,
        "checks":"unused","toolchain":"example"}))
    .unwrap();
    let worker = Worker::new(Lane::new(cfg).await.unwrap());
    let (memory, _) = MemoryHub::scripted();
    memory.rights(&crate::rights(true));
    memory.only("req.builder.override", &["operator"]);
    let h: Bus = Arc::new(memory.connect("builder.host-a"));
    let mut build = record(FIRST, "pass");
    build["issue"] = 12.into();
    h.doc_create(&key(FIRST), build).await.unwrap();
    let task = json!({"repo":"demo","issue":12,"closed_at":"2026-12-28T10:00:00Z",
        "folded":{"place":1,"id":"e"}});
    let state = memory.connect("state");
    state
        .doc_create("doc.state.task.demo.12", task)
        .await
        .unwrap();
    worker.look_at_left(h.as_ref()).await.unwrap();

    let op = memory.connect("operator");
    let args = ["tree-remove", "--left", "host-a", "--reason", "full"].map(String::from);
    let mut requests = h.requests("builder").await.unwrap();
    let serve = async {
        let ask = requests.next().await.unwrap().unwrap();
        let m = ask.message.clone().unwrap();
        let ov = serde_json::from_value(m.body.clone()).unwrap();
        worker.way(h.clone(), &m, &ov).await.unwrap();
        let reply = hgl_ai_kit::Reply::done().body(&m.env.id);
        h.answer(&m, reply).await.unwrap();
        ask.ack().await.unwrap();
        std::future::pending::<()>().await
    };
    let done = tokio::select! {
        done = crate::cli::client(&op, "override", &args, None) => match done {
            Ok(done) => done.value,
            Err(error) => {
                let told = error.downcast_ref::<hgl_ai_kit::command::WithValue>();
                panic!("{error}: {:?}", told.map(|told| &told.value));
            }
        },
        () = serve => unreachable!(),
    };
    assert_eq!(done[0]["state"], "removed");
    assert!(!place.exists());
    let saved = done[0]["why"].as_str().unwrap();
    let bundle = saved.strip_prefix("work saved in ").unwrap();
    let forge = root.join("forge");
    git(&forge, &["fetch", bundle, "HEAD:refs/heads/saved"]);
    assert_eq!(git(&forge, &["rev-parse", "saved"]), commit);
    assert_eq!(git(&forge, &["show", "saved:work"]), "of a turn");
}
