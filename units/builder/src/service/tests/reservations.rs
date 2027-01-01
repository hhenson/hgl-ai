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
    assert_eq!(w.pack(h.as_ref(), FIRST).await.unwrap().summary.id, FIRST);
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
async fn slow_transfer_write_renews_before_the_local_offer() {
    slow_transfer(false).await;
}

#[tokio::test(start_paused = true)]
async fn consecutive_slow_writes_release_the_read_guard_at_the_request_deadline() {
    slow_transfer(true).await;
}

async fn slow_transfer(outlast_request: bool) {
    let (memory, clock) = MemoryHub::scripted();
    let (memory, h) = on(memory);
    let root = tempfile::tempdir().unwrap();
    let w = worker(&root.path().canonicalize().unwrap()).await;
    w.lane.cfg.waits.set(crate::waits::Waits {
        transfer_idle: std::time::Duration::from_secs(1),
        ..Default::default()
    });
    let mut d = prepared(&w, h.as_ref(), FIRST, FIRST).await;
    w.store_result(h.as_ref(), &mut d).await.unwrap();
    w.mark_gone(h.as_ref(), FIRST, false).await.unwrap();
    clock.advance(chrono::Duration::seconds(59));
    let point = format!("wrote:{}", key(FIRST));
    let write = memory.gate(&point);
    let second = outlast_request.then(|| memory.gate(&point));
    let body = json!({"id":FIRST,"step":"artifacts/pack/tests.toml","bytes":"0-2"});
    let deadline = h.clock().now() + chrono::Duration::seconds(3);
    let offer = w.local_read_until(
        h.as_ref(),
        "req.builder.artifact",
        &body,
        true,
        Some(deadline),
    );
    let delay = async {
        write.reached().await;
        // Both the original reservation and the proposed transfer lease expire.
        clock.advance(chrono::Duration::seconds(2));
        write.open();
        if let Some(second) = second {
            second.reached().await;
            clock.advance(chrono::Duration::seconds(2));
            second.open();
        }
    };
    let (reply, ()) = tokio::join!(offer, delay);
    let reply = reply.unwrap();
    if outlast_request {
        assert_eq!(reply.state, hgl_ai_kit::State::Refused);
        assert!(reply.value.is_none());
        assert!(w.pack_access.try_write().is_ok());
        w.sweep_packs(h.as_ref()).await.unwrap();
        assert!(!file(&w, FIRST).exists());
        return;
    }
    let value = reply.value.unwrap();
    w.sweep_packs(h.as_ref()).await.unwrap();
    assert_eq!(
        std::fs::read(value["path"].as_str().unwrap()).unwrap(),
        b"demo"
    );
    clock.advance(chrono::Duration::seconds(1));
    w.sweep_packs(h.as_ref()).await.unwrap();
    assert!(!file(&w, FIRST).exists());
}

#[tokio::test(start_paused = true)]
async fn named_run_survives_restart_between_pieces_and_before_local_open() {
    let (memory, clock) = MemoryHub::scripted();
    let (_, h) = on(memory);
    let root = tempfile::tempdir().unwrap();
    let path = root.path().canonicalize().unwrap();
    let w = worker(&path).await;
    for id in [FIRST, SECOND] {
        let mut d = prepared(&w, h.as_ref(), id, FIRST).await;
        w.store_result(h.as_ref(), &mut d).await.unwrap();
    }
    // req.tester.programs writes no run document.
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
    clock.advance(chrono::Duration::minutes(4));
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
    // The second range renews protection beyond the initial lease.
    clock.advance(chrono::Duration::minutes(2));
    w.sweep_packs(h.as_ref()).await.unwrap();
    assert!(file(&w, FIRST).exists());
    clock.advance(chrono::Duration::minutes(4));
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
async fn retry_submission_survives_the_first_read_after_creation() {
    let (memory, clock) = MemoryHub::scripted();
    let (_, h) = on(memory);
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let mut parent = kept_request(&w, h.as_ref());
    parent["status"] = "not-run".into();
    h.doc_create(&key(FIRST), parent.clone()).await.unwrap();
    let mut child = w.initial(h.as_ref(), SECOND, parent["asked"].clone());
    child["reservation_parent"] = FIRST.into();
    let away = Faulty::at(&h, "get", &key(SECOND), Fault::Away, 1);
    let submission = w.submit(away, child);
    tokio::pin!(submission);
    assert!(submission.as_mut().now_or_never().is_none());
    let queued = get(h.as_ref(), SECOND).await.unwrap();
    assert_eq!(queued.value["status"], "queued");
    assert!(!w.active.lock().unwrap().contains_key(SECOND));
    clock.advance(chrono::Duration::from_std(w.lane.cfg.waits.get().result_retry).unwrap());
    let reply = submission.await.unwrap();
    assert_eq!(reply.state, hgl_ai_kit::State::Accepted);
    assert!(!reply.repeated);
    assert!(w.active.lock().unwrap().contains_key(SECOND));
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

#[tokio::test(start_paused = true)]
async fn remote_release_fences_the_last_write_of_a_retry() {
    let (memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let original = worker(root.path()).await;
    let mut cfg = original.lane.cfg.clone();
    cfg.host = "host-b".into();
    cfg.root = root.path().join("peer");
    let peer = Worker::new(Lane::new(cfg).await.unwrap());
    let parent = kept_request(&original, h.as_ref());
    h.doc_create(&key(FIRST), parent.clone()).await.unwrap();
    let mut child = prepared(&peer, h.as_ref(), SECOND, SECOND).await;
    let mut running = get(h.as_ref(), SECOND).await.unwrap();
    for row in [&mut child.value, &mut running.value] {
        row["host"] = "host-b".into();
        row["reservation_parent"] = FIRST.into();
        row["compile_only"] = parent["compile_only"].clone();
    }
    child.revision = h
        .doc_update(&running.name, running.value, running.revision)
        .await
        .unwrap();
    let gate = memory.gate(&format!("put:{}", key(SECOND)));
    let finish = peer.store_result(h.as_ref(), &mut child);
    let release = async {
        gate.reached().await;
        original
            .end_pack(h.as_ref(), FIRST, Some(FIRST))
            .await
            .unwrap();
        let pending = get(h.as_ref(), SECOND).await.unwrap();
        assert_eq!(pending.value["reservation_ended"]["reason"], "release");
        gate.open();
    };
    let (saved, ()) = tokio::join!(finish, release);
    saved.unwrap();
    let row = get(h.as_ref(), SECOND).await.unwrap().value;
    assert_eq!(row["proof"], "compiled");
    assert_eq!(row["reservation_ended"]["reason"], "release");
    assert!(row["pack_bytes"].is_null());
    assert!(!peer.protected(h.as_ref(), SECOND).await.unwrap());
}

#[tokio::test(start_paused = true)]
async fn sweep_finishes_a_release_interrupted_after_the_parent_write() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let mut child = prepared(&w, h.as_ref(), SECOND, SECOND).await;
    let mut parent = record(FIRST, "not-run");
    parent["compile_only"] = child.value["compile_only"].clone();
    h.doc_create(&key(FIRST), parent.clone()).await.unwrap();
    child.value["reservation_parent"] = FIRST.into();
    w.store_result(h.as_ref(), &mut child).await.unwrap();
    assert!(w.protected(h.as_ref(), SECOND).await.unwrap());
    let end = json!({"at":utc_stamp(h.clock().now()), "reason":"release"});
    parent["reservation_ended"] = end.clone();
    owner::replace(h.as_ref(), &key(FIRST), parent)
        .await
        .unwrap();
    drop(w);
    let w = worker(root.path()).await;
    w.sweep_packs(h.as_ref()).await.unwrap();
    assert_eq!(
        get(h.as_ref(), SECOND).await.unwrap().value["reservation_ended"],
        end
    );
    assert!(!w.protected(h.as_ref(), SECOND).await.unwrap());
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

const TESTS: &str = "repo='demo'\n[[step]]\nname='suite'\nrun='true'\n[[step]]\nname='night'\nrun='true'\non=['nightly']\n[[step]]\nname='train'\nrun='true'\non=['train']\n";

async fn kept(w: &Worker, h: &dyn Hub) -> Message {
    let (d, ask) = unpublished(w, h).await;
    publish(h, &d.value, &w.lane).await.unwrap();
    ask
}

async fn unpublished(w: &Worker, h: &dyn Hub) -> (Doc, Message) {
    let mut d = prepared(w, h, FIRST, FIRST).await;
    std::fs::write(file(w, FIRST), TESTS).unwrap();
    let r = &mut d.value;
    let head = "a".repeat(40);
    let about = json!({"repo":"demo","pr":42,"head":head});
    r["head"] = head.clone().into();
    r["recipe_rev"] = 41.into();
    r["steps"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"name":"compile","status":"pass"}));
    r["gate_plan"] = json!({"build":[{"name":"compile","status":"pass"},{"name":"pack","status":"pass"}],"tests":null,"tree":r["tree"],"base":r["base_sha"],"recipe_rev":41});
    let now = utc_stamp(h.clock().now());
    let until = utc_stamp(h.clock().now() + chrono::Duration::minutes(5));
    r["asked"] = json!({"request":{"env":{"id":"compile-demo","sender":"lander","v":3,"kind":"req.builder.run","time":now,"about":about,"until":until,"reply":"_INBOX.lander.keep"},
        "body":{"id":FIRST,"repo":"demo","head":head,"issue":42,"base":r["base_sha"],"full":true,"purpose":"gate","unit":"demo","platform":"linux","arch":"x86_64","requester":"lander","compile_only":r["compile_only"]}}});
    let m = json!({"env":{"id":"gate-demo","sender":"lander","v":1,"kind":"req.builder.gate","host":"host-a","time":now,"until":until,"reply":"_INBOX.lander.gate","about":about},
        "body":{"build":FIRST,"unit":"demo","tree":r["tree"],"base_sha":r["base_sha"],"stack":FIRST,"platform":"linux","arch":"x86_64","recipe_rev":41,"test_rev":crate::digest(TESTS.as_bytes()),"plan":[{"name":"suite"},{"name":"train"}]}});
    w.store_result(h, &mut d).await.unwrap();
    (
        d,
        Message::decode(m.to_string().as_bytes(), hgl_ai_kit::Place::new("REQ", 2)).unwrap(),
    )
}

#[tokio::test(start_paused = true)]
async fn gate_once_even_before_claim_and_after_release_restart_and_pruning() {
    let (memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let mut m = kept(&w, h.as_ref()).await;
    let (a, b) = tokio::join!(w.request(h.clone(), &m), w.request(h.clone(), &m));
    let a = a.unwrap();
    assert_eq!(a.state, hgl_ai_kit::State::Accepted, "{a:?}");
    assert_eq!(a.value, b.unwrap().value);
    let run = a.value.unwrap()["id"].clone();
    let r = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(r["gate"]["request"], m.to_json());
    assert_eq!(r["gate"]["run"], run);
    let shown = crate::render::status(&r);
    for part in ["lander", "gate-demo", run.as_str().unwrap()] {
        assert!(shown.contains(part), "{shown}");
    }
    w.end_pack(h.as_ref(), FIRST, Some(FIRST)).await.unwrap();
    drop(w);
    let w = worker(root.path()).await;
    w.mark_gone(h.as_ref(), FIRST, false).await.unwrap();
    assert!(file(&w, FIRST).exists());
    let name = format!("doc.tester.run.{}", run.as_str().unwrap());
    let mut row = json!({"id":run,"build":FIRST,"purpose":"gate","status":"running","asked":{"event":{"id":r["gate"]["event"]}}});
    memory.rights(&json!({"unit":"tester","identity":"tester"}));
    let tester = memory.connect("tester");
    let rev = tester.doc_create(&name, row.clone()).await.unwrap();
    w.sweep_packs(h.as_ref()).await.unwrap();
    assert!(file(&w, FIRST).exists());
    row["status"] = "not-run".into();
    tester.doc_update(&name, row, rev).await.unwrap();
    w.sweep_packs(h.as_ref()).await.unwrap();
    assert!(!file(&w, FIRST).exists());
    m.env.id = "another-gate".into();
    assert_eq!(
        w.request(h.clone(), &m).await.unwrap().value.unwrap()["id"],
        run
    );
    assert_eq!(
        get(h.as_ref(), FIRST).await.unwrap().value["gate"],
        r["gate"]
    );
}

#[tokio::test(start_paused = true)]
async fn gate_refusals_are_bound_and_survive_restart() {
    let (memory, clock) = MemoryHub::scripted();
    let (_, h) = on(memory);
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let original = kept(&w, h.as_ref()).await;
    let mut late = original.clone();
    late.env.until = Some(h.clock().now());
    assert!(w.request(h.clone(), &late).await.unwrap().value.is_none());
    for (key, value, kind) in [
        ("host", json!("elsewhere"), "wrong_host"),
        ("build", json!(SECOND), "not_compiled"),
        ("unit", json!("elsewhere"), "wrong_scope"),
        ("tree", json!("c".repeat(40)), "wrong_tree"),
        ("base_sha", json!("b".repeat(40)), "wrong_base"),
        ("stack", json!(SECOND), "stale_stack"),
        ("arch", json!("aarch64"), "wrong_platform"),
        ("plan", json!([]), "wrong_plan"),
        ("test_rev", json!(9), "wrong_plan"),
        ("recipe_rev", json!(9), "wrong_plan"),
    ] {
        let mut m = original.clone();
        m.env.id = format!("bad-{key}");
        if key == "host" {
            m.env.host = Some("elsewhere".into());
        } else {
            m.body[key] = value;
        }
        let answer = w.request(h.clone(), &m).await.unwrap();
        assert_eq!(answer.value.unwrap()["kind"], kind);
        m.body["stack"] = "changed".into();
        assert!(w.request(h.clone(), &m).await.unwrap().value.is_none());
    }
    for (index, plan) in [
        json!([{"name":"suite"}]),
        json!([{"name":"train"},{"name":"suite"}]),
        json!([{"name":"suite"},{"name":"train"},{"name":"night"}]),
    ]
    .into_iter()
    .enumerate()
    {
        let mut m = original.clone();
        m.env.id = format!("plan-{index}");
        m.body["plan"] = plan;
        assert_eq!(
            w.request(h.clone(), &m).await.unwrap().value.unwrap()["kind"],
            "wrong_plan"
        );
    }
    std::fs::remove_file(file(&w, FIRST)).unwrap();
    let refused = w.request(h.clone(), &original).await.unwrap();
    assert_eq!(refused.value.as_ref().unwrap()["kind"], "pack_missing");
    std::fs::write(file(&w, FIRST), TESTS).unwrap();
    drop(w);
    let w = worker(root.path()).await;
    assert_eq!(
        w.request(h.clone(), &original).await.unwrap().value,
        refused.value
    );
    let mut redelivery = original.clone();
    redelivery.env.until = Some(h.clock().now());
    assert_eq!(w.request(h.clone(), &redelivery).await.unwrap(), refused);
    clock.advance(chrono::Duration::minutes(1));
    let mut m = original;
    m.env.id = "expired".into();
    assert_eq!(
        w.request(h, &m).await.unwrap().value.unwrap()["kind"],
        "pack_expired"
    );
}

#[tokio::test(start_paused = true)]
async fn released_first_cannot_be_gated() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let m = kept(&w, h.as_ref()).await;
    w.end_pack(h.as_ref(), FIRST, Some(FIRST)).await.unwrap();
    assert_eq!(
        w.request(h, &m).await.unwrap().value.unwrap()["kind"],
        "stale_stack"
    );
}

#[tokio::test(start_paused = true)]
async fn failed_builtin_cannot_prove_compilation() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let mut d = prepared(&w, h.as_ref(), FIRST, FIRST).await;
    d.value["compile_only"]["quick_steps"] = json!(["checks-change"]);
    d.value["steps"]
        .as_array_mut()
        .unwrap()
        .push(json!({"name":"checks-change","status":"fail"}));
    w.store_result(h.as_ref(), &mut d).await.unwrap();
    assert_eq!(d.value["status"], "fail");
    assert!(d.value["proof"].is_null());
}

#[tokio::test(start_paused = true)]
async fn reservation_must_be_live_when_admission_gets_the_lock() {
    let (memory, clock) = MemoryHub::scripted();
    let (_, h) = on(memory);
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let ask = kept(&w, h.as_ref()).await;
    let guard = w.pack_changes.lock().await;
    let admission = w.request(h.clone(), &ask);
    tokio::pin!(admission);
    assert!(admission.as_mut().now_or_never().is_none());
    clock.advance(chrono::Duration::minutes(1));
    drop(guard);
    assert_eq!(
        admission.await.unwrap().value.unwrap()["kind"],
        "pack_expired"
    );
    assert!(get(h.as_ref(), FIRST).await.unwrap().value["gate"].is_null());
}

#[tokio::test(start_paused = true)]
async fn locked_admission_survives_expiry_and_restart() {
    for point in ["get", "put"] {
        locked_admission(point).await;
    }
}

async fn locked_admission(point: &str) {
    let (memory, clock) = MemoryHub::scripted();
    let (memory, h) = on(memory);
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let ask = kept(&w, h.as_ref()).await;
    let barrier = memory.gate(&format!("{point}:{}", key(FIRST)));
    let admit = w.request(h.clone(), &ask);
    let expire = async {
        barrier.reached().await;
        let release = w.end_pack(h.as_ref(), FIRST, Some(FIRST));
        tokio::pin!(release);
        assert!(release.as_mut().now_or_never().is_none());
        clock.advance(chrono::Duration::minutes(1));
        barrier.open();
        release.await.unwrap();
    };
    let (answer, ()) = tokio::join!(admit, expire);
    let answer = answer.unwrap();
    assert_eq!(answer.state, hgl_ai_kit::State::Accepted);
    drop(w);
    let w = worker(root.path()).await;
    w.mark_gone(h.as_ref(), FIRST, false).await.unwrap();
    w.sweep_packs(h.as_ref()).await.unwrap();
    assert!(file(&w, FIRST).exists());
    let r = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(r["gate"]["run"], answer.value.unwrap()["id"]);
    assert_eq!(r["reservation_ended"]["reason"], "deadline");
}

#[tokio::test(start_paused = true)]
async fn packed_bytes_and_build_rows_must_still_match() {
    let (_, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let mut m = kept(&w, h.as_ref()).await;
    std::fs::write(file(&w, FIRST), TESTS.replace("suite", "other")).unwrap();
    assert_eq!(
        w.request(h.clone(), &m).await.unwrap().value.unwrap()["kind"],
        "pack_missing"
    );
    std::fs::write(file(&w, FIRST), TESTS).unwrap();
    m.env.id = "missing-result".into();
    let mut d = get(h.as_ref(), FIRST).await.unwrap();
    d.value["steps"].as_array_mut().unwrap().remove(0);
    h.doc_update(&d.name, d.value, d.revision).await.unwrap();
    assert_eq!(
        w.request(h.clone(), &m).await.unwrap().value.unwrap()["kind"],
        "wrong_plan"
    );
    assert!(get(h.as_ref(), FIRST).await.unwrap().value["gate"].is_null());
}

async fn kept_alias(w: &Worker, h: &dyn Hub) -> Message {
    let mut m = kept(w, h).await;
    let source = get(h, FIRST).await.unwrap();
    let mut alias = prepared(w, h, SECOND, FIRST).await;
    let reused = alias.value["reused"].clone();
    alias.value = source.value.clone();
    alias.value.as_object_mut().unwrap().remove("published");
    alias.value["reused"] = reused;
    alias.value["id"] = SECOND.into();
    alias.value["asked"]["request"]["env"]["id"] = "another-compile".into();
    alias.value["asked"]["request"]["body"]["id"] = SECOND.into();
    w.store_result(h, &mut alias).await.unwrap();
    publish(h, &alias.value, &w.lane).await.unwrap();
    m.body["build"] = SECOND.into();
    w.end_pack(h, FIRST, Some(FIRST)).await.unwrap();
    m
}

#[tokio::test(start_paused = true)]
async fn restart_fences_a_gate_write_still_in_flight_on_an_alias() {
    for end_first in [false, true] {
        let (memory, clock) = MemoryHub::scripted();
        let (memory, h) = on(memory);
        let root = tempfile::tempdir().unwrap();
        let old = worker(root.path()).await;
        let ask = kept_alias(&old, h.as_ref()).await;
        let write = memory.gate(&format!("put:{}", key(SECOND)));
        let restart = async {
            write.reached().await;
            clock.advance(chrono::Duration::minutes(1));
            let new = worker(root.path()).await;
            // The producer has ended. The alias looks expired, but the
            // old process's write can still win on the alias revision.
            new.mark_gone(h.as_ref(), FIRST, false).await.unwrap();
            assert!(file(&new, FIRST).exists());
            if end_first {
                new.sweep_packs(h.as_ref()).await.unwrap();
                let ended = get(h.as_ref(), SECOND).await.unwrap();
                assert_eq!(ended.value["reservation_ended"]["reason"], "deadline");
                assert!(!file(&new, FIRST).exists());
            }
            write.open();
            new
        };
        let (reply, new) = tokio::join!(old.request(h.clone(), &ask), restart);
        let reply = reply.unwrap();
        new.sweep_packs(h.as_ref()).await.unwrap();
        let alias = get(h.as_ref(), SECOND).await.unwrap().value;
        assert_eq!(alias["reservation_ended"]["reason"], "deadline");
        if end_first {
            assert_eq!(reply.value.unwrap()["kind"], "pack_expired");
            assert!(alias["gate"].is_null());
        } else {
            assert_eq!(reply.state, hgl_ai_kit::State::Accepted);
            assert_eq!(alias["gate"]["run"], reply.value.unwrap()["id"]);
            assert!(file(&new, FIRST).exists());
        }
    }
}

#[tokio::test(start_paused = true)]
async fn gate_of_reused_compile_checks_and_pins_the_producer() {
    let (memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let mut m = kept_alias(&w, h.as_ref()).await;
    let mut d = get(h.as_ref(), FIRST).await.unwrap();
    let tree = d.value["tree"].clone();
    d.value["tree"] = "b".repeat(40).into();
    let rev = h
        .doc_update(&d.name, d.value.clone(), d.revision)
        .await
        .unwrap();
    assert_eq!(
        w.request(h.clone(), &m).await.unwrap().value.unwrap()["kind"],
        "wrong_tree"
    );
    d.value["tree"] = tree;
    h.doc_update(&d.name, d.value, rev).await.unwrap();
    m.env.id = "gate-alias".into();
    let barrier = memory.gate(&format!("put:{}", key(SECOND)));
    let replacing = async {
        barrier.reached().await;
        let mark = w.marking.lock();
        tokio::pin!(mark);
        assert!(mark.as_mut().now_or_never().is_none());
        barrier.open();
        let _guard = mark.await;
        let leader = get(h.as_ref(), FIRST).await.unwrap();
        replace_work(h.as_ref(), &m, leader, THIRD, &json!({"id":THIRD}), None)
            .await
            .unwrap();
    };
    let (answer, ()) = tokio::join!(w.request(h.clone(), &m), replacing);
    assert_eq!(answer.unwrap().state, hgl_ai_kit::State::Accepted);
    w.end_pack(h.as_ref(), SECOND, Some(FIRST)).await.unwrap();
    w.mark_gone(h.as_ref(), FIRST, false).await.unwrap();
    assert!(file(&w, FIRST).exists());
}

#[tokio::test(start_paused = true)]
async fn published_event_precedes_marker_and_transport_loss_does_not_decide() {
    let (memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let (row, ask) = unpublished(&w, h.as_ref()).await;
    let marker = memory.gate(&format!("put:{}", row.name));
    let admit = async {
        marker.reached().await;
        assert!(get(h.as_ref(), FIRST).await.unwrap().value["published"].is_null());
        let away = Faulty::at(&h, "fetch", &format!("result-{FIRST}"), Fault::Away, 1);
        assert!(is_away(&w.request(away, &ask).await.unwrap_err()));
        let answer = w.request(h.clone(), &ask).await.unwrap();
        assert_eq!(answer.state, hgl_ai_kit::State::Accepted);
        marker.open();
        answer.value.unwrap()["id"].clone()
    };
    let (published, run) = tokio::join!(publish(h.as_ref(), &row.value, &w.lane), admit);
    published.unwrap();
    let current = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(current["published"], true);
    assert_eq!(current["gate"]["run"], run);
}

#[tokio::test(start_paused = true)]
async fn missing_event_with_write_only_notes_is_a_durable_refusal() {
    let (memory, h) = hub();
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let mut ask = kept(&w, h.as_ref()).await;
    let event = h.fetch(&format!("result-{FIRST}")).await.unwrap().unwrap();
    memory.remove(&event.place);
    memory.reads("builder", &["doc.tester.run.>".into()]);
    assert!(matches!(
        h.fetch(&event.env.id).await,
        Err(HubError::Denied { .. })
    ));
    let answer = w.request(h.clone(), &ask).await.unwrap();
    assert_eq!(answer.value.as_ref().unwrap()["kind"], "not_compiled");
    drop(w);
    ask.env.until = Some(h.clock().now());
    let w = worker(root.path()).await;
    assert_eq!(w.request(h, &ask).await.unwrap(), answer);
}

#[tokio::test(start_paused = true)]
async fn lost_gate_write_ack_replays_after_request_deadline() {
    let (memory, clock) = MemoryHub::scripted();
    let (memory, h) = on(memory);
    let root = tempfile::tempdir().unwrap();
    let w = worker(root.path()).await;
    let mut ask = kept(&w, h.as_ref()).await;
    let lost = Faulty::at(&h, "put", &key(FIRST), Fault::Lost, 1);
    assert!(is_away(&w.request(lost, &ask).await.unwrap_err()));
    let r = get(h.as_ref(), FIRST).await.unwrap().value;
    drop(w);
    clock.advance(chrono::Duration::minutes(6));
    let w = worker(root.path()).await;
    w.sweep_packs(h.as_ref()).await.unwrap();
    w.mark_gone(h.as_ref(), FIRST, false).await.unwrap();
    assert!(file(&w, FIRST).exists());
    let replay = w.request(h.clone(), &ask).await.unwrap();
    assert_eq!(replay.value.as_ref().unwrap()["id"], r["gate"]["run"]);
    assert_eq!(w.request(h.clone(), &ask).await.unwrap(), replay);
    let writes = memory.writes().len();
    ask.env.id = "never-received".into();
    assert!(w.request(h, &ask).await.unwrap().value.is_none());
    assert_eq!(memory.writes().len(), writes);
}
