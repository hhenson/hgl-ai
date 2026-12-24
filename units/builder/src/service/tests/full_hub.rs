//! A hub with no room (hgl-ai#3940): what frees it, and what goes on once it has some.
use super::{
    faulty::{Fault, Faulty},
    *,
};
use hgl_ai_kit::{Answer, State, clock::ScriptedClock};
use std::collections::BTreeMap;

const STEP: &str = "artifacts/check/report";

fn site() -> (MemoryHub, ScriptedClock, Bus) {
    let (memory, clock) = MemoryHub::scripted();
    let (memory, h) = on(memory);
    (memory, clock, h)
}

/// `asker` asks `worker` for a piece under `id`, and gets it.
async fn piece(h: &Bus, worker: &Worker, asker: &dyn Hub, id: &str, taken: Option<&str>) {
    let mut body = json!({"id":FIRST,"step":STEP,"bytes":"0-65536"});
    if let Some(taken) = taken {
        body["taken"] = taken.into();
    }
    let until = asker.clock().now() + chrono::Duration::seconds(60);
    let served = async {
        let mut asks = h.requests("builder").await.unwrap();
        let d = asks.next().await.unwrap().unwrap();
        let m = d.message.clone().unwrap();
        let reply = worker.request(h.clone(), &m).await.unwrap();
        h.answer(&m, reply.body(&m.env.id)).await.unwrap();
        d.ack().await.unwrap();
    };
    let draft = Draft::new("req.builder.artifact", body).id(id);
    let (answer, ()) = tokio::join!(asker.request(draft, until), served);
    let Answer::Reply(m) = answer.unwrap() else {
        panic!("no reply to {id}")
    };
    let reply = Reply::of(&m.body).unwrap().1;
    assert_eq!(reply.state, State::Done, "{reply:?}");
}

/// The requests whose reply on the hub is still the piece.
fn kept(memory: &MemoryHub) -> Vec<String> {
    let last: BTreeMap<_, _> = memory
        .replies()
        .into_iter()
        .map(|(_, m)| Reply::of(&m.body).unwrap())
        .collect();
    let pieces = last.into_iter().filter(|(_, r)| r.state == State::Done);
    pieces.map(|(id, _)| id).collect()
}

/// Run `work` while the clock goes on by the wait between two tries.
pub(super) async fn with_time<T>(clock: &ScriptedClock, work: impl Future<Output = T>) -> T {
    let time = async {
        loop {
            tokio::task::yield_now().await;
            clock.advance(chrono::Duration::seconds(15));
        }
    };
    tokio::select! {
        biased;
        done = work => done,
        () = time => unreachable!(),
    }
}

#[tokio::test(start_paused = true)]
async fn a_piece_leaves_the_hub_once_taken_or_once_its_askers_wait_has_ended() {
    let (memory, clock, h) = site();
    let root = tempfile::tempdir().unwrap();
    let worker = log_fixture(root.path(), h.as_ref(), b"").await;
    let (tester, deploy) = (memory.connect("tester"), memory.connect("deploy"));
    piece(&h, &worker, &tester, "a", None).await;
    piece(&h, &worker, &tester, "b", Some("a")).await;
    memory.until(|m| kept(m) == ["b"]).await;
    // Another asker says nothing of this one's.
    piece(&h, &worker, &deploy, "c", Some("b")).await;
    piece(&h, &worker, &tester, "d", None).await;
    piece(&h, &worker, &tester, "e", Some("d")).await;
    memory.until(|m| kept(m) == ["b", "c", "e"]).await;

    clock.advance(chrono::Duration::seconds(89));
    tokio::task::yield_now().await;
    assert_eq!(kept(&memory), ["b", "c", "e"]);
    // The hub has no room for the first of the short answers.
    memory.cut("reply.builder.artifact", 0);
    clock.advance(chrono::Duration::seconds(1));
    with_time(&clock, memory.until(|m| kept(m).is_empty())).await;

    // The next piece is looked after again.
    piece(&h, &worker, &tester, "f", None).await;
    assert_eq!(kept(&memory), ["f"]);
    with_time(&clock, memory.until(|m| kept(m).is_empty())).await;
}

#[tokio::test(start_paused = true)]
async fn the_result_of_an_ended_build_waits_for_room_on_the_hub() {
    for full in [key(FIRST), "evt.builder.built".to_owned()] {
        let (memory, clock, h) = site();
        let root = tempfile::tempdir().unwrap();
        let worker = worker(root.path()).await;
        h.doc_create(&key(FIRST), record(FIRST, "running"))
            .await
            .unwrap();
        let mut d = get(h.as_ref(), FIRST).await.unwrap();
        d.value["status"] = "pass".into();
        memory.cut(&full, 0);
        with_time(&clock, worker.conclude(h.as_ref(), d, None))
            .await
            .unwrap();
        let row = get(h.as_ref(), FIRST).await.unwrap().value;
        assert_eq!(
            (&row["status"], &row["published"]),
            (&json!("pass"), &json!(true))
        );
        let built = memory.stored().into_iter();
        assert_eq!(
            built.filter(|s| s.subject == "evt.builder.built").count(),
            1
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_result_that_waits_for_the_hub_is_left_to_a_successor() {
    let (memory, _, h) = site();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    h.doc_create(&key(FIRST), record(FIRST, "running"))
        .await
        .unwrap();
    let d = get(h.as_ref(), FIRST).await.unwrap();
    memory.cut(&key(FIRST), 0);
    let mut ended = std::pin::pin!(worker.conclude(h.as_ref(), d, Some("ended")));
    assert!(ended.as_mut().now_or_never().is_none());
    worker.fenced.cancel();
    let error = ended.await.unwrap_err();
    assert_eq!(error.to_string(), "successor took over");
    let row = get(h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["status"], "running");
}

/// hgl-ai#4518: a dispatch that came while the end had the build's place did nothing.
#[tokio::test(start_paused = true)]
async fn a_queued_build_is_ended_once_the_hub_says_who_owns_the_lane() {
    let (_memory, clock, h) = site();
    let root = tempfile::tempdir().unwrap();
    let worker = worker(root.path()).await;
    let owner = "doc.builder.owner.host-a";
    let taken = h.doc_create(owner, json!({})).await.unwrap();
    worker
        .generation
        .store(taken.0, std::sync::atomic::Ordering::SeqCst);
    h.doc_create(&key(FIRST), record(FIRST, "queued"))
        .await
        .unwrap();
    let away = Faulty::at(&h, "get", owner, Fault::Away, 1);
    let ended = with_time(&clock, worker.end(away.as_ref(), FIRST)).await;
    let ended = ended.unwrap().value;
    assert_eq!(ended["not_run_cause"], "ended", "{ended}");
    assert!(worker.active.lock().unwrap().is_empty());
}

/// hgl-ai#4518: neither the last progress nor the read after it reaches the hub.
#[tokio::test(start_paused = true)]
async fn a_finished_build_waits_for_its_record_and_leaves_a_successors() {
    for successor in [false, true] {
        let (memory, clock, h) = site();
        let root = tempfile::tempdir().unwrap();
        let worker = worker(root.path()).await;
        h.doc_create(&key(FIRST), record(FIRST, "running"))
            .await
            .unwrap();
        let mut d = get(h.as_ref(), FIRST).await.unwrap();
        let mut row = Row::of(&mut d);
        memory.cut(&key(FIRST), 0);
        let last = |r: &mut Value| r["total_steps"] = 2.into();
        assert!(!worker.state(h.as_ref(), &mut row, last).await);
        if successor {
            let mut now = get(h.as_ref(), FIRST).await.unwrap();
            now.value["owner"] = 9.into();
            h.doc_update(&now.name, now.value, now.revision)
                .await
                .unwrap();
            worker
                .generation
                .store(8, std::sync::atomic::Ordering::SeqCst);
        }
        let away = Faulty::at(&h, "get", &key(FIRST), Fault::Away, 2);
        let settled = worker.settle_done(away.as_ref(), FIRST, &mut row);
        let settled = with_time(&clock, settled).await;
        if successor {
            assert_eq!(settled.unwrap_err().to_string(), "successor took over");
            continue;
        }
        settled.unwrap();
        d.value["status"] = "pass".into();
        worker.conclude(h.as_ref(), d, None).await.unwrap();
        let row = get(h.as_ref(), FIRST).await.unwrap().value;
        assert_eq!(row["status"], "pass", "{row}");
    }
}

/// On a real JetStream server: the stream holds one piece however many are read, and a
/// result that its store has no room for is saved once it has.
#[cfg(feature = "integration")]
#[tokio::test]
async fn jetstream_keeps_one_piece_and_takes_a_result_once_it_has_room() {
    use hgl_ai_kit::testing::layout::{LaidOut, Layout};
    let layout = Layout::built().unwrap();
    let identity = |unit: &str| {
        let row = layout.units.iter().find(|u| u.unit == unit).unwrap();
        match row.per_host {
            true => format!("{unit}.host-a"),
            false => unit.to_owned(),
        }
    };
    let (own, asks) = (identity("builder"), identity("tester"));
    let live = LaidOut::start(&layout, &[&own, &asks]).await;
    let clock = Arc::new(hgl_ai_kit::UtcClock);
    let h: Bus = Arc::new(live.connect(&own, clock.clone()).await.unwrap());
    let tester = live.connect(&asks, clock).await.unwrap();
    let root = tempfile::tempdir().unwrap();
    let reader = log_fixture(root.path(), h.as_ref(), b"").await;
    let report = root
        .path()
        .join("artifacts")
        .join(FIRST)
        .join("check/report");
    std::fs::write(report, vec![b'x'; 65536]).unwrap();
    let mut last = None::<String>;
    for n in 0..20 {
        let id = format!("piece-{n}");
        piece(&h, &reader, &tester, &id, last.as_deref()).await;
        last = Some(id);
    }
    let mut freed = reader.replies.freed.subscribe();
    freed.wait_for(|n| *n == 19).await.unwrap();
    let bytes = live.admin().get_stream("REPLY").await.unwrap();
    let bytes = bytes.cached_info().state.bytes;
    // A piece is 87 KB as the reply has it, and a short answer some hundred bytes.
    assert!((80_000..110_000).contains(&bytes), "{bytes}");

    let file = root.path().join("host.toml");
    std::fs::write(&file, "[builder.waits]\nresult_retry = '1s'\n").unwrap();
    let mut cfg: crate::lane::Settings =
        serde_json::from_value(json!({"host":"host-a","root":root.path(),"tree":"unused",
            "checks":"unused","toolchain":"example"}))
        .unwrap();
    cfg.waits = crate::waits::Live::of(file);
    let worker = Worker::new(Lane::new(cfg).await.unwrap());
    h.doc_create(&key(SECOND), record(SECOND, "running"))
        .await
        .unwrap();
    let mut d = get(h.as_ref(), SECOND).await.unwrap();
    d.value["status"] = "pass".into();
    let room = async |bytes: i64| {
        let stream = live.admin().get_stream("KV_doc_builder").await.unwrap();
        let mut config = stream.cached_info().config.clone();
        config.max_bytes = bytes;
        live.admin().update_stream(config).await.unwrap();
    };
    room(1).await;
    let refused = worker.finish(h.as_ref(), d.clone(), None).await;
    assert!(is_away(&refused.unwrap_err()));
    let mut ended = std::pin::pin!(worker.conclude(h.as_ref(), d, None));
    tokio::select! {
        ended = &mut ended => panic!("saved without room: {ended:?}"),
        () = room(-1) => {}
    }
    ended.await.unwrap();
    let row = get(h.as_ref(), SECOND).await.unwrap().value;
    assert_eq!(row["status"], "pass");
}
