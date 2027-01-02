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
        worker.replies.answer(h, &m, reply).await.unwrap();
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

/// hgl-ai#6604: and what was removed is no longer given.
#[tokio::test(start_paused = true)]
async fn pieces_leave_no_document_and_only_the_first_reads_the_records() {
    let (memory, clock, h) = site();
    let root = tempfile::tempdir().unwrap();
    let worker = log_fixture(root.path(), h.as_ref(), b"").await;
    let tester = memory.connect("tester");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = calls.clone();
    let h = Faulty::picked(&h, move |call, name, _| {
        if name.starts_with("doc.") {
            seen.lock().unwrap().push(format!("{call} {name}"));
        }
        Fault::No
    });
    let written = memory.writes().len();
    piece(&h, &worker, &tester, "a", None).await;
    assert!(!std::mem::take(&mut *calls.lock().unwrap()).is_empty());
    for (id, taken) in [("b", "a"), ("c", "b"), ("d", "c")] {
        piece(&h, &worker, &tester, id, Some(taken)).await;
    }
    memory.until(|m| kept(m) == ["d"]).await;
    assert_eq!(*calls.lock().unwrap(), [""; 0]);
    assert_eq!(memory.writes().len(), written);
    // Nobody takes the last one.
    with_time(&clock, memory.until(|m| kept(m).is_empty())).await;

    std::fs::remove_dir_all(root.path().join("artifacts").join(FIRST)).unwrap();
    let mut ask = message(&json!({"id":FIRST,"step":STEP,"bytes":"0-6"}));
    ask.env.kind = "req.builder.artifact".into();
    assert!(worker.request(h.clone(), &ask).await.is_err());
}

/// The request of a piece as the builder has it, and the piece.
async fn asked(
    memory: &MemoryHub,
    h: &Bus,
    worker: &Worker,
    seconds: i64,
) -> (hgl_ai_kit::Delivery, Message, Reply) {
    let tester = memory.connect("tester");
    let until = h.clock().now() + chrono::Duration::seconds(seconds);
    let body = json!({"id":FIRST,"step":STEP,"bytes":"0-6"});
    tokio::spawn(async move {
        let draft = Draft::new("req.builder.artifact", body).id("a");
        tester.request(draft, until).await
    });
    let mut asks = h.requests("builder").await.unwrap();
    let delivery = asks.next().await.unwrap().unwrap();
    let m = delivery.message.clone().unwrap();
    let reply = worker.request(h.clone(), &m).await.unwrap();
    (delivery, m, reply)
}

#[tokio::test(start_paused = true)]
async fn a_piece_that_arrives_after_its_short_answer_does_not_replace_it() {
    let (memory, clock, h) = site();
    let root = tempfile::tempdir().unwrap();
    let worker = log_fixture(root.path(), h.as_ref(), b"").await;
    let (_delivery, m, reply) = asked(&memory, &h, &worker, 60).await;
    let held = memory.gate(&format!("answer:{}", m.env.reply.as_ref().unwrap()));
    let mut freed = worker.replies.freed.subscribe();
    let late = async {
        held.reached().await;
        with_time(&clock, freed.changed()).await.unwrap();
        held.open();
    };
    let (sent, ()) = tokio::join!(worker.replies.answer(&h, &m, reply.clone()), late);
    sent.unwrap();
    assert_eq!(memory.replies().len(), 1);
    assert!(kept(&memory).is_empty());

    // Its asker has gone: no bytes are sent.
    worker.replies.answer(&h, &m, reply).await.unwrap();
    assert_eq!(memory.replies().len(), 1);
}

/// hgl-ai#6604: whatever became of the first answer, the same bytes come under a new ID.
#[tokio::test(start_paused = true)]
async fn a_piece_whose_reply_was_lost_or_is_gone_is_given_again_under_a_new_id() {
    for gone in [false, true] {
        let (memory, clock, h) = site();
        let root = tempfile::tempdir().unwrap();
        let worker = log_fixture(root.path(), h.as_ref(), b"").await;
        let (delivery, m, reply) = asked(&memory, &h, &worker, 60).await;
        let subject = m.env.reply.clone().unwrap();
        if gone {
            worker.replies.answer(&h, &m, reply.clone()).await.unwrap();
            with_time(&clock, memory.until(|m| kept(m).is_empty())).await;
            // Not the piece again, also where the request is delivered again.
            worker.replies.answer(&h, &m, reply.clone()).await.unwrap();
            assert!(kept(&memory).is_empty());
        } else {
            memory.cut("reply.builder.artifact", 0);
            let lost = worker.replies.answer(&h, &m, reply.clone()).await;
            assert!(lost.is_err() && memory.take_reply(&subject).is_none());
        }
        delivery.ack().await.unwrap();
        // It checks that the answer is the piece.
        piece(&h, &worker, &memory.connect("tester"), "b", None).await;
        let last = memory.replies().pop().unwrap().1;
        let again = Reply::of(&last.body).unwrap().1.value.unwrap();
        assert_eq!(again["data"], reply.value.unwrap()["data"]);
    }
}

/// hgl-ai#5911: also after the hub has dropped the short answer, before the wait is over.
#[tokio::test(start_paused = true)]
async fn a_taken_piece_that_is_asked_for_again_by_a_redelivery_is_not_given() {
    let (memory, clock, h) = site();
    let root = tempfile::tempdir().unwrap();
    let worker = log_fixture(root.path(), h.as_ref(), b"").await;
    let tester = memory.connect("tester");
    let (_delivery, m, reply) = asked(&memory, &h, &worker, 1800).await;
    worker.replies.answer(&h, &m, reply).await.unwrap();
    piece(&h, &worker, &tester, "b", Some("a")).await;
    memory.until(|m| kept(m) == ["b"]).await;
    for aged_out in [false, true] {
        if aged_out {
            clock.advance(chrono::Duration::seconds(600));
            assert!(memory.take_reply(m.env.reply.as_ref().unwrap()).is_some());
        }
        let again = worker.request(h.clone(), &m).await.unwrap();
        assert_eq!(again.state, State::Refused, "{again:?}");
        worker.replies.answer(&h, &m, again).await.unwrap();
        assert!(!kept(&memory).contains(&"a".to_owned()));
    }
    piece(&h, &worker, &tester, "c", None).await;
    assert!(kept(&memory).contains(&"c".to_owned()));
}

#[tokio::test(start_paused = true)]
async fn a_short_answer_that_the_hub_always_refuses_is_given_up() {
    let (memory, clock, h) = site();
    let root = tempfile::tempdir().unwrap();
    let worker = log_fixture(root.path(), h.as_ref(), b"").await;
    let tries = Arc::new(Mutex::new(0));
    let counted = tries.clone();
    let h = Faulty::picked(&h, move |call, id, body| {
        if (call, id) == ("answer", "a") && body["state"] == "refused" {
            *counted.lock().unwrap() += 1;
            return Fault::Invalid;
        }
        Fault::No
    });
    let tester = memory.connect("tester");
    piece(&h, &worker, &tester, "a", None).await;
    let mut freed = worker.replies.freed.subscribe();
    // Each of these waits for longer than the time between two tries.
    for id in ["b", "c", "d", "e", "f", "g", "h"] {
        piece(&h, &worker, &tester, id, None).await;
        with_time(&clock, freed.changed()).await.unwrap();
    }
    assert_eq!(*tries.lock().unwrap(), 5);
}

/// The hub refuses the first short answer while the piece itself is still on its way.
#[tokio::test(start_paused = true)]
async fn a_piece_that_arrives_after_a_refused_short_answer_is_freed_too() {
    let (memory, clock, h) = site();
    let root = tempfile::tempdir().unwrap();
    let worker = log_fixture(root.path(), h.as_ref(), b"").await;
    let (_delivery, m, reply) = asked(&memory, &h, &worker, 60).await;
    let held = memory.gate(&format!("answer:{}", m.env.reply.as_ref().unwrap()));
    let (refused, once) = tokio::sync::oneshot::channel();
    let refused = Mutex::new(Some(refused));
    let h = Faulty::picked(&h, move |call, _, body| {
        if call == "answer"
            && body["state"] == "refused"
            && let Some(refused) = refused.lock().unwrap().take()
        {
            refused.send(()).unwrap();
            return Fault::Invalid;
        }
        Fault::No
    });
    let mut freed = worker.replies.freed.subscribe();
    let late = async {
        held.reached().await;
        with_time(&clock, once).await.unwrap();
        held.open();
    };
    let (sent, ()) = tokio::join!(worker.replies.answer(&h, &m, reply), late);
    sent.unwrap();
    assert_eq!(kept(&memory), ["a"]);
    with_time(&clock, freed.changed()).await.unwrap();
    assert!(kept(&memory).is_empty());
}

/// A delivery comes again after the file was removed, before its asker read the piece.
#[tokio::test(start_paused = true)]
async fn the_first_answer_to_a_request_for_a_piece_stays() {
    let (memory, _, h) = site();
    let root = tempfile::tempdir().unwrap();
    let worker = log_fixture(root.path(), h.as_ref(), b"").await;
    let (_delivery, m, reply) = asked(&memory, &h, &worker, 60).await;
    worker.replies.answer(&h, &m, reply).await.unwrap();
    let removed = Reply::refused("no artifacts");
    worker.replies.answer(&h, &m, removed).await.unwrap();
    assert_eq!(kept(&memory), ["a"]);
}

#[tokio::test(start_paused = true)]
async fn a_late_offer_of_a_file_is_refused() {
    let (memory, clock, h) = site();
    let root = tempfile::tempdir().unwrap();
    let worker = log_fixture(root.path(), h.as_ref(), b"").await;
    let (_delivery, m, _) = asked(&memory, &h, &worker, 60).await;
    clock.advance(chrono::Duration::seconds(60));
    let offer = Reply::value(json!({"path":"report","size":6}));
    worker.replies.answer(&h, &m, offer).await.unwrap();
    let last = memory.replies().pop().unwrap().1;
    let reply = Reply::of(&last.body).unwrap().1;
    assert_eq!(reply, Reply::refused("late: received after its until"));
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
    let ended = with_time(&clock, worker.end(away.as_ref(), FIRST, None)).await;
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

crate::integration_items!("src_service_tests_full_hub.rs");
