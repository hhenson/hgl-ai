use super::*;

fn file(w: &Worker, id: &str) -> std::path::PathBuf {
    w.lane
        .cfg
        .root
        .join("artifacts")
        .join(id)
        .join("pack/tests.toml")
}
async fn prepared(w: &Worker, h: &dyn Hub, id: &str, producer: &str) -> Doc {
    let mut r = record(id, "running");
    r["purpose"] = "gate".into();
    let until = utc_stamp(h.clock().now() + chrono::Duration::minutes(1));
    r["compile_only"] = json!({"keep":{"stack":id,"until":until}});
    h.doc_create(&key(id), r).await.unwrap();
    let mut d = get(h, id).await.unwrap();
    d.value["tree"] = "1".repeat(40).into();
    d.value["base_sha"] = "2".repeat(40).into();
    d.value["status"] = "pass".into();
    d.value["steps"] =
        json!([{"name":"pack","status":"pass","artifacts":["artifacts/pack/tests.toml"]}]);
    if producer == id {
        let path = file(w, id);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"demo").unwrap();
    } else {
        d.value["reused"] = json!({"from":producer,"host":"host-a","how":"pass"});
    }
    d
}

#[tokio::test(start_paused = true)]
async fn restart_before_first_use() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let mut d = prepared(&w, h.as_ref(), FIRST, FIRST).await;
    w.store_result(h.as_ref(), &mut d).await.unwrap();
    drop(w);
    let w = worker(root.path()).await;
    w.mark_gone(h.as_ref(), FIRST, false).await.unwrap();
    let r = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(r["proof"], "compiled");
    assert_eq!(r["pack_bytes"], 4);
    let shown = crate::cli::client(h.as_ref(), "show", &[FIRST.into()], None)
        .await
        .unwrap();
    for part in [
        "compiled",
        "stack generation",
        FIRST,
        "4 bytes",
        r["compile_only"]["keep"]["until"].as_str().unwrap(),
    ] {
        assert!(shown.text.contains(part), "{}", shown.text);
    }
    assert_eq!(w.pack(h.as_ref(), FIRST).await.unwrap().id, FIRST);
    assert_eq!(std::fs::read(file(&w, FIRST)).unwrap(), b"demo");
}

#[tokio::test(start_paused = true)]
async fn release_during_compile_is_final_and_generation_scoped() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let mut d = prepared(&w, h.as_ref(), FIRST, FIRST).await;
    let mut release = message(&json!({"build":FIRST,"stack":FIRST}));
    release.env.kind = "req.builder.release-pack".into();
    release.env.v = 1;
    release.env.sender = "lander".into();
    for host in [None, Some("host-b".to_owned())] {
        release.env.host = host;
        assert!(w.request(h.clone(), &release).await.is_err());
    }
    release.env.host = Some("host-a".into());
    release.body["stack"] = SECOND.into();
    assert!(w.request(h.clone(), &release).await.is_err());
    release.body["stack"] = FIRST.into();
    let mut progress = get(h.as_ref(), FIRST).await.unwrap();
    assert_eq!(
        w.request(h.clone(), &release).await.unwrap().state,
        hgl_ai_kit::State::Done
    );
    let end = get(h.as_ref(), FIRST).await.unwrap();
    assert_eq!(
        w.request(h.clone(), &release).await.unwrap().state,
        hgl_ai_kit::State::Done
    );
    assert_eq!(get(h.as_ref(), FIRST).await.unwrap().revision, end.revision);
    progress.value["phase"] = "cleanup".into();
    w.save(h.as_ref(), &mut progress).await.unwrap();
    assert_eq!(
        progress.value["reservation_ended"],
        end.value["reservation_ended"]
    );
    w.store_result(h.as_ref(), &mut d).await.unwrap();
    assert_eq!(d.value["proof"], "compiled");
    assert_eq!(d.value["reservation_ended"]["reason"], "release");
    assert_eq!(d.value["reservation_ended"], end.value["reservation_ended"]);
}

#[tokio::test(start_paused = true)]
async fn deadline_does_not_interrupt_a_reader() {
    let (memory, clock) = MemoryHub::scripted();
    let (_, h) = on(memory);
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let mut d = prepared(&w, h.as_ref(), FIRST, FIRST).await;
    w.store_result(h.as_ref(), &mut d).await.unwrap();
    w.mark_gone(h.as_ref(), FIRST, false).await.unwrap();
    let (start, started) = tokio::sync::oneshot::channel();
    let (finish, finished) = tokio::sync::oneshot::channel();
    *w.lane
        .cfg
        .script
        .as_ref()
        .unwrap()
        .artifact_read
        .lock()
        .unwrap() = Some(Box::new(move || {
        let _ = start.send(());
        let _ = futures::executor::block_on(finished);
    }));
    let reader = w.clone();
    let bus = h.clone();
    let read = tokio::spawn(async move {
        reader
            .local_read(
                bus.as_ref(),
                "req.builder.artifact",
                &json!({"id":FIRST,"step":"artifacts/pack/tests.toml"}),
                false,
            )
            .await
            .unwrap()
    });
    started.await.unwrap();
    clock.advance(chrono::Duration::minutes(2));
    w.end_pack(h.as_ref(), FIRST, None).await.unwrap();
    let r = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(
        r["reservation_ended"]["at"],
        r["compile_only"]["keep"]["until"]
    );
    let prune = w.sweep_packs(h.as_ref());
    tokio::pin!(prune);
    assert!(prune.as_mut().now_or_never().is_none());
    assert_eq!(std::fs::read(file(&w, FIRST)).unwrap(), b"demo");
    finish.send(()).unwrap();
    assert_eq!(
        read.await.unwrap().value.unwrap()["data"],
        STANDARD.encode(b"demo")
    );
    prune.await.unwrap();
    assert!(!file(&w, FIRST).exists());
}

#[tokio::test(start_paused = true)]
async fn one_charge_per_producer_until_last_release() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    w.lane.cfg.waits.set(crate::waits::Waits {
        kept_bytes: 4,
        ..Default::default()
    });
    for id in [FIRST, SECOND, THIRD] {
        let mut d = prepared(&w, h.as_ref(), id, if id == THIRD { THIRD } else { FIRST }).await;
        w.store_result(h.as_ref(), &mut d).await.unwrap();
        if id == THIRD {
            assert_eq!(d.value["status"], "fail");
            assert!(d.value["proof"].is_null());
            let stack = "x".repeat(160);
            d.value["compile_only"]["keep"]["stack"] = stack.clone().into();
            let show = crate::render::status(&d.value);
            assert!(
                show.contains(&stack) && show.contains("not reserved"),
                "{show}"
            );
            assert!(
                d.value["reason"]
                    .as_str()
                    .unwrap()
                    .contains("need 4 bytes, 0 available")
            );
        } else {
            assert_eq!(d.value["proof"], "compiled");
        }
    }
    w.end_pack(h.as_ref(), FIRST, Some(FIRST)).await.unwrap();
    w.mark_gone(h.as_ref(), FIRST, false).await.unwrap();
    assert!(file(&w, FIRST).exists());
    w.end_pack(h.as_ref(), SECOND, Some(SECOND)).await.unwrap();
    w.sweep_packs(h.as_ref()).await.unwrap();
    assert!(!file(&w, FIRST).exists());
}

#[tokio::test(start_paused = true)]
async fn deadlines_are_bounded_by_the_live_setting_and_the_contract() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let check = |seconds| {
        let until = utc_stamp(h.clock().now() + chrono::Duration::seconds(seconds));
        w.check_deadline(
            h.as_ref(),
            &json!({"compile_only":{"keep":{"until":until}}}),
        )
    };
    assert!(check(0).is_err());
    assert!(check(86400).is_ok());
    assert!(check(86401).is_err());
    w.lane.cfg.waits.set(crate::waits::Waits {
        keep_limit: std::time::Duration::from_secs(60),
        ..Default::default()
    });
    assert!(check(61).is_err());
}

#[tokio::test(start_paused = true)]
async fn missing_executable_after_restart_refuses_reuse() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let mut first = prepared(&w, h.as_ref(), FIRST, FIRST).await;
    let program = file(&w, FIRST).with_file_name("tests").join("suite");
    std::fs::create_dir_all(program.parent().unwrap()).unwrap();
    std::fs::write(&program, b"test").unwrap();
    first.value["steps"][0]["artifacts"]
        .as_array_mut()
        .unwrap()
        .push("artifacts/pack/tests/suite".into());
    w.store_result(h.as_ref(), &mut first).await.unwrap();
    assert_eq!(first.value["proof"], "compiled");
    drop(w);
    std::fs::rename(&program, program.with_file_name("other")).unwrap();
    let w = worker(root.path()).await;
    let mut second = prepared(&w, h.as_ref(), SECOND, FIRST).await;
    w.store_result(h.as_ref(), &mut second).await.unwrap();
    assert_eq!(second.value["status"], "fail");
    assert!(second.value["proof"].is_null() && second.value["pack_bytes"].is_null());
    assert!(
        second.value["reason"]
            .as_str()
            .unwrap()
            .contains("tests/suite")
    );
}

#[tokio::test(start_paused = true)]
async fn expiry_between_pieces_and_before_local_open() {
    let (memory, clock) = MemoryHub::scripted();
    let (memory, h) = on(memory);
    memory.unit("tester", "tester", true);
    let tester = memory.connect("tester.host-a");
    let root = tempfile::tempdir().unwrap();
    let path = root.path().canonicalize().unwrap();
    let w = worker(&path).await;
    for id in [FIRST, SECOND] {
        let mut d = prepared(&w, h.as_ref(), id, FIRST).await;
        w.store_result(h.as_ref(), &mut d).await.unwrap();
    }
    let name = "doc.tester.run.transfer";
    tester
        .doc_create(name, json!({"status":"running","build":SECOND}))
        .await
        .unwrap();
    w.mark_gone(h.as_ref(), FIRST, false).await.unwrap();
    let kind = "req.builder.artifact";
    let mut b = json!({"id":SECOND,"step":"artifacts/pack/tests.toml","bytes":"0-2"});
    let piece = w
        .local_read(h.as_ref(), kind, &b, false)
        .await
        .unwrap()
        .value
        .unwrap();
    assert_eq!(piece["data"], STANDARD.encode(b"de"));
    let offer = w
        .local_read(h.as_ref(), kind, &b, true)
        .await
        .unwrap()
        .value
        .unwrap();
    drop(w);
    clock.advance(chrono::Duration::minutes(2));
    let w = worker(&path).await;
    w.sweep_packs(h.as_ref()).await.unwrap();
    assert_eq!(
        std::fs::read(offer["path"].as_str().unwrap()).unwrap(),
        b"demo"
    );
    b["bytes"] = "2-4".into();
    let piece = w
        .local_read(h.as_ref(), kind, &b, false)
        .await
        .unwrap()
        .value
        .unwrap();
    assert_eq!(piece["data"], STANDARD.encode(b"mo"));
    let run = tester.doc_get(name).await.unwrap().unwrap();
    tester
        .doc_update(name, json!({"status":"pass","build":SECOND}), run.revision)
        .await
        .unwrap();
    clock.advance(chrono::Duration::minutes(1));
    w.sweep_packs(h.as_ref()).await.unwrap();
    assert!(!file(&w, FIRST).exists());
}

fn kept_request(w: &Worker, h: &dyn Hub) -> Value {
    let until = utc_stamp(h.clock().now() + chrono::Duration::seconds(1));
    w.initial(
        h,
        FIRST,
        json!({"request":{"env":{"v":3,"sender":"lander"},"body":{
            "repo":"demo","unit":"demo","purpose":"gate","id":FIRST,
            "compile_only":{"keep":{"stack":FIRST,"until":until}}
        }}}),
    )
}

#[tokio::test(start_paused = true)]
async fn admission_outlasting_keep_refuses_only_a_new_id() {
    let (memory, clock) = MemoryHub::scripted();
    let (_, h) = on(memory);
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let mut r = kept_request(&w, h.as_ref());
    w.check_deadline(h.as_ref(), &r).unwrap();
    w.stamp(h.as_ref(), &mut r).await.unwrap();
    clock.advance(chrono::Duration::seconds(2));
    assert!(w.submit(h.clone(), r.clone()).await.is_err());
    assert!(h.doc_get(&key(FIRST)).await.unwrap().is_none());
    r["status"] = "pass".into();
    h.doc_create(&key(FIRST), r.clone()).await.unwrap();
    assert!(w.submit(h.clone(), r).await.unwrap().repeated);
}

#[tokio::test(start_paused = true)]
async fn release_during_retry_validation_is_inherited() {
    let (memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    w.quiesce();
    let mut old = kept_request(&w, h.as_ref());
    old["status"] = "not-run".into();
    h.doc_create(&key(FIRST), old.clone()).await.unwrap();
    let gate = memory.gate(&format!("get:{}", key(SECOND)));
    let m = message(&json!({}));
    let retry = w.again_as(h.clone(), &m, &old, "again", SECOND.into());
    let release = async {
        gate.reached().await;
        w.end_pack(h.as_ref(), FIRST, Some(FIRST)).await.unwrap();
        gate.open();
    };
    let (answer, ()) = tokio::join!(retry, release);
    answer.unwrap();
    let r = get(h.as_ref(), SECOND).await.unwrap().value;
    assert_eq!(r["reservation_ended"]["reason"], "release");
}

#[test]
fn only_ordinary_gates_hand_off_release_tests() {
    assert_eq!(
        request::handoff(&json!({"purpose":"gate"})),
        Some(json!({"release":true}))
    );
    assert_eq!(
        request::handoff(&json!({"purpose":"gate","compile_only":{}})),
        None
    );
}
