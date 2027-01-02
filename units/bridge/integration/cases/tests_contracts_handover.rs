#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_second_bridge_only_reads_a_seat_and_passes_the_end_of_its_turn_on() {
    let mut w = W::new().await;
    let first = w.start().await;
    let (place, doc) = running_turn(&w).await;
    let bound = w.seats("bound").len();
    let (busy, mut second) = beside(&mut w.h).await;
    // The beat tries the lock again, and comes before the request that follows it.
    w.beats(1).await;
    w.h.check_loop(&mut second).await;
    assert_eq!(w.h.doc(DOC).await, doc);
    assert_eq!(w.h.events("evt.bridge.turn").len(), 1);
    assert_eq!(w.seats("bound").len(), bound);
    let end = json!({"turn":doc["turn"]["id"],"decision":{"action":"end"},"reason":"stop"});
    let end = w.h.p.ask("bridge", "run", end).unwrap();
    second.wait(|s| s.answered.contains(&end)).await;
    assert_eq!(w.h.p.reply(&end).unwrap().body["state"], "accepted");
    w.h.ack(&place).await;
    assert_eq!(w.roles.runs().len(), 1);
    let turns = w.h.events("evt.bridge.turn");
    assert_eq!(turns.len(), 2);
    assert_ne!(turns[1].body["ending"]["kind"], "restart");
    busy.open();
    second.stop().await.unwrap();
    first.stop().await.unwrap();
    w.check();
}

#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn the_second_bridge_recovers_the_turn_at_its_beat_once_the_first_is_gone() {
    let mut w = W::new().await;
    let first = w.start().await;
    let (place, doc) = running_turn(&w).await;
    let alone = json!({"outcome":"clean","messages":[],"owed_end":paid(H1, true)});
    w.roles.answer(2, alone);
    let (busy, second) = beside(&mut w.h).await;
    busy.open();
    first.stop().await.unwrap();
    assert_eq!(w.h.doc(DOC).await["turn"]["id"], doc["turn"]["id"]);
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    let ended = w
        .until(DOC, |d| d["turns"][0]["owed"]["done"]["published"] == true)
        .await;
    w.h.ack(&place).await;
    let failed = &ended["turns"][0]["body"];
    assert_eq!(failed["id"], doc["turn"]["id"]);
    assert_eq!(failed["ending"]["kind"], "restart");
    assert_eq!(w.roles.runs()[1]["owed"]["turn"], doc["turn"]["end_id"]);
    second.stop().await.unwrap();
    w.check();
}

/// The bind is written by the bridge that is asked. What it leaves to be said is said by
/// the one that has the worker.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_bind_without_the_lock_publishes_nothing_of_the_turn_that_it_ends() {
    let mut w = W::new().await;
    let (turn, mut doc) = running_worker(&w, false).await;
    // Its host is gone: no bind writes over a turn of the host that it binds to.
    doc["bindings"][0]["host"] = json!("third");
    // It prepared, so a bridge that has the worker states its start at once.
    doc["turn"]["prepared"] = json!({});
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    let at = bridge.doc_get(DOC).await.unwrap().unwrap().revision;
    bridge.doc_update(DOC, doc, at).await.unwrap();
    let held = has_seat(&w.h, "worker.impl.demo.12");
    let mut running = w.start().await;
    let mut over = here("impl", 2);
    over["over"] = json!(true);
    let reply = w.ask(over).await;
    assert_eq!(reply["state"], "done", "{reply}");
    w.h.check_loop(&mut running).await;
    let doc = w.h.doc(DOC).await;
    assert!(doc.get("turn").is_none());
    assert_eq!(doc["bindings"][1]["number"], 2);
    assert!(w.h.events("evt.bridge.turn").is_empty());
    assert!(w.seats("bound").is_empty());
    drop(held);
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.h.p
        .hub
        .until(|hub| messages(hub, "evt.bridge.turn").len() == 2)
        .await;
    let turns = w.h.events("evt.bridge.turn");
    assert_eq!(turns[0].body["phase"], "started");
    assert_eq!(turns[1].body["outcome"], "displaced");
    assert!(turns.iter().all(|t| t.body["id"] == turn["id"]));
    running.stop().await.unwrap();
    w.check();
}

/// Nothing here holds the desk's document, so its bridge can write a wait after the look
/// at it, and before the turn is written.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_turn_is_taken_back_where_the_other_bridges_desk_waits_on_its_tree_meanwhile() {
    for legacy in [false, true] {
        desk_wait_during_admission(legacy).await;
    }
}

#[cfg(feature = "integration")]
async fn desk_wait_during_admission(legacy: bool) {
    let mut w = W::new().await;
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    let desk = json!({"seat":{"kind":"control","name":"desk"},"serving":PLAYED_HOST,"asks":[]});
    let at = bridge.doc_create(SEAT, desk.clone()).await.unwrap();
    let _held = has_seat(&w.h, "desk");
    let mut running = w.start().await;
    w.bind("impl", 1).await;
    // A writer's turn with no round end would owe one, which runs alone after it.
    w.roles.answers(wrote(H1));
    let start = w.h.p.hub.gate(&format!("put:{DOC}"));
    let place = w.assign("raced").await;
    start.reached().await;
    let mut waits = desk.clone();
    waits["asks"] = if legacy {
        json!([legacy_build(&w.h.p, &desk["seat"]).await])
    } else {
        json!([{"id":"req-0104-7c1e","kind":"build","task":{"repo":"demo","issue":12}}])
    };
    let at = bridge.doc_update(SEAT, waits, at).await.unwrap();
    start.open();
    w.h.p
        .hub
        .until(|hub| {
            let writes = hub.writes();
            let mut of = writes.iter().filter(|w| w.name == DOC);
            of.any(|w| w.value.get("turn").is_some()) && of.any(|w| w.value.get("turn").is_none())
        })
        .await;
    // A beat looks at the desk again, and comes before the request that follows it.
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.h.check_loop(&mut running).await;
    assert!(w.h.doc(DOC).await.get("turn").is_none());
    assert!(w.roles.runs().is_empty());
    assert!(w.h.events("evt.bridge.turn").is_empty());
    let note = bridge.doc_get("doc.bridge.note.raced").await.unwrap();
    assert!(note.is_none_or(|note| note.value.get("end").is_none()));
    // The wait is over, and the note runs.
    bridge.doc_update(SEAT, desk, at).await.unwrap();
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.h.ack(&place).await;
    assert_eq!(w.roles.runs().len(), 1);
    running.stop().await.unwrap();
    w.check();
}

/// To free a claim the other bridge takes the lock that a role needs, so a turn would end
/// busy, and its note with it (hgl-ai#5032).
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_note_waits_while_the_other_bridge_frees_a_claim_on_its_tree() {
    let mut w = W::new().await;
    let mut running = w.start().await;
    w.bind("impl", 1).await;
    let freeing = has_seat(&w.h, &tree_lock());
    let place = w.assign("waits").await;
    w.taken("waits").await;
    // A beat tries again, and comes before the request that follows it.
    w.beats(1).await;
    w.h.check_loop(&mut running).await;
    assert!(w.h.doc(DOC).await.get("turn").is_none());
    assert!(w.roles.runs().is_empty());
    let bridge = w.h.p.connect(&w.h.p.identity("bridge"));
    let note = bridge.doc_get("doc.bridge.note.waits").await.unwrap();
    assert!(note.is_none_or(|note| note.value.get("end").is_none()));
    drop(freeing);
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.h.ack(&place).await;
    assert_eq!(w.roles.runs().len(), 1);
    running.stop().await.unwrap();
    w.check();
}

/// The other bridge frees no claim there meanwhile.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_turn_has_the_lock_of_its_tree_until_its_command_ends() {
    let mut w = W::new().await;
    let running = w.start().await;
    let (place, doc) = running_turn(&w).await;
    let file = format!("seats/{}.lock", tree_lock());
    let lock = std::fs::File::open(w.h.opts.data_dir.join(file)).unwrap();
    assert!(lock.try_lock().is_err());
    w.end_turn(&doc["turn"]["id"]).await;
    w.h.ack(&place).await;
    lock.try_lock().unwrap();
    running.stop().await.unwrap();
    w.check();
}

/// The old bridge ends its turn as if nobody had told it to stop. A request about that turn
/// comes to the new one, which has the other seats meanwhile.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_bridge_told_to_stop_ends_its_turn_beside_the_next_one() {
    let mut w = W::new().await;
    w.roles.answer(2, quiet());
    w.roles.answer(3, quiet());
    let r = rolled(&w).await;
    let own = w.h.send("own").await;
    w.h.ack(&own).await;
    let next = w.assign("next").await;
    // Several leases long. The old one keeps its worker, and the note waits.
    for _ in 0..6 {
        beat_both(&w, &r.place).await;
    }
    assert!(!r.first.is_finished());
    assert_eq!(notes_of(&w.roles.runs()), ["long", "own"]);
    assert_eq!(w.h.doc(DOC).await["turn"]["id"], r.turn);
    w.end_turn(&r.turn).await;
    w.h.ack(&r.place).await;
    r.first.await.unwrap().unwrap();
    let ended = w.turns("ended");
    let ended = ended.iter().find(|t| t.body["id"] == r.turn).unwrap();
    assert_eq!(ended.body["outcome"], "clean", "{}", ended.body);
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.h.ack(&next).await;
    assert_eq!(notes_of(&w.roles.runs()), ["long", "own", "next"]);
    assert!(w.turns("failed").is_empty());
    r.stop.send(()).unwrap();
    r.second.await.unwrap().unwrap();
    w.check();
}

/// The host may restart only once neither bridge has a turn.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_restart_hold_in_a_handover_gets_one_stopped_after_both_are_done() {
    let mut w = W::new().await;
    let r = rolled(&w).await;
    let mut held = worker_rules();
    held["dispatch_hold"]["holds"] = json!([restart()]);
    w.h.change(held).await;
    w.h.p
        .hub
        .until(|hub| {
            let states = messages(hub, "evt.bridge.seat");
            states.iter().any(|m| m.body["state"] == "held")
        })
        .await;
    for _ in 0..2 {
        beat_both(&w, &r.place).await;
    }
    assert!(w.h.events("evt.bridge.drain").is_empty());
    w.end_turn(&r.turn).await;
    w.h.ack(&r.place).await;
    r.first.await.unwrap().unwrap();
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    w.h.p
        .hub
        .until(|hub| !messages(hub, "evt.bridge.drain").is_empty())
        .await;
    w.beats(1).await;
    let drains = w.h.events("evt.bridge.drain");
    assert_eq!(drains.len(), 1);
    assert_eq!(drains[0].body["outcome"], "stopped");
    r.stop.send(()).unwrap();
    r.second.await.unwrap().unwrap();
    w.check();
}

/// The stop comes while the seat loop is at a note, which could start a turn in that step.
/// Nor does the service take a request any more, which that loop would not answer.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_stop_during_a_step_starts_no_turn_and_takes_no_request() {
    let mut h = H::new(json!([])).await;
    let hub = h.p.connect(&h.p.identity("bridge"));
    let (stop, served) = h.serve_on(hub.clone());
    h.p.hub
        .until(|hub| messages(hub, "evt.bridge.account").len() == 2)
        .await;
    h.state("idle", None).await;
    let step = h.p.hub.gate("get:doc.bridge.note.one");
    let place = h.send("one").await;
    step.reached().await;
    stop.send(()).unwrap();
    let gone = json!({"turn":"gone","decision":{"action":"end"},"reason":"cancel"});
    let asked = h.p.ask("bridge", "run", gone).unwrap();
    // Its standby cannot serve before the step is over.
    let (stop_next, next) = h.serve_on(hub);
    h.ups(2).await;
    assert!(h.p.reply(&asked).is_none());
    step.open();
    served.await.unwrap().unwrap();
    assert!(h.events("evt.bridge.turn").is_empty());
    let returned = |e: &Ev| matches!(e, Ev::Nak(_));
    assert!(h.p.hub.events(&place).iter().any(returned));
    // The next one answers, once the hub gives again what its standby returned.
    h.ups(3).await;
    h.p.clock.advance(chrono::Duration::seconds(1));
    h.p.hub.until(|_| h.p.reply(&asked).is_some()).await;
    assert_eq!(h.p.reply(&asked).unwrap().body["state"], "done");
    stop_next.send(()).unwrap();
    next.await.unwrap().unwrap();
    h.check();
}

/// The new bridge read the login before the old one's turn spent its allowance.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_last_turn_that_spends_the_allowance_holds_the_next_bridges_notes() {
    let mut w = W::new().await;
    let mut spent = wrote(H1);
    spent["outcome"] = json!("quota");
    spent["why"] = json!("allowance spent");
    spent["run"]["result_ok"] = json!(false);
    w.roles.answer(1, spent);
    w.roles.answer(2, quiet());
    let r = rolled(&w).await;
    // It has its reading, which allows a turn.
    let own = w.h.send("own").await;
    w.h.ack(&own).await;
    w.end_turn(&r.turn).await;
    w.h.ack(&r.place).await;
    r.first.await.unwrap().unwrap();
    // Every later reading here has figures from before that turn.
    let late = w.h.send("late").await;
    w.h.state("limited", None).await;
    beat_desk(&w).await;
    beat_desk(&w).await;
    assert!(!w.h.p.hub.events(&late).contains(&Ev::Ack));
    assert_eq!(notes_of(&w.roles.runs()), ["long", "own"]);
    r.stop.send(()).unwrap();
    r.second.await.unwrap().unwrap();
    w.check();
}

/// The old bridge tells of a spent allowance while the new one is at the note that would
/// start a turn. That step ends in no turn, though the loop has not heard yet.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn an_allowance_spent_during_an_admission_starts_no_turn() {
    for desk in [true, false] {
        let mut w = W::new().await;
        w.roles.answers(quiet());
        let mut running = w.start().await;
        w.bind("impl", 1).await;
        w.h.p
            .hub
            .until(|hub| messages(hub, "evt.bridge.account").len() == 2)
            .await;
        w.h.check_loop(&mut running).await;
        let step = w.h.p.hub.gate("get:doc.bridge.note.late");
        let place = if desk {
            w.h.send("late").await
        } else {
            w.assign("late").await
        };
        step.reached().await;
        let at = kit::clock::utc_stamp(w.h.p.clock.now());
        let told = json!({"login":{"ended_at":at,"ran_out_at":at}});
        let old = w.h.p.connect(&w.h.p.identity("bridge"));
        let name = format!("doc.bridge.last-turns.{PLAYED_HOST}");
        old.doc_create(&name, told).await.unwrap();
        step.open();
        w.h.state("limited", None).await;
        w.h.check_loop(&mut running).await;
        assert!(w.h.events("evt.bridge.turn").is_empty(), "{desk}");
        assert!(w.roles.runs().is_empty(), "{desk}");
        assert!(!w.h.p.hub.events(&place).contains(&Ev::Ack), "{desk}");
        let doc = w.h.doc(if desk { SEAT } else { DOC }).await;
        assert!(doc.get("turn").is_none(), "{doc}");
        running.stop().await.unwrap();
        w.check();
    }
}

/// A bind gives the worker another login while its last turn still ends. That turn spent
/// the one that it ran under.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_displaced_last_turn_tells_of_the_login_that_it_ran_under() {
    let mut w = W::new().await;
    let mut spent = wrote(H1);
    spent["outcome"] = json!("quota");
    spent["why"] = json!("allowance spent");
    spent["run"]["result_ok"] = json!(false);
    w.roles.answer(1, spent);
    let r = rolled(&w).await;
    let (other, _theirs) = w.second().await;
    let mut over = there("impl", 2);
    over["over"] = json!(true);
    let reply = w.ask(over).await;
    assert_eq!(reply["state"], "done", "{reply}");
    r.first.await.unwrap().unwrap();
    let told =
        w.h.doc(&format!("doc.bridge.last-turns.{PLAYED_HOST}"))
            .await;
    assert!(told["login"]["ran_out_at"].is_string(), "{told}");
    assert!(told.get("other").is_none(), "{told}");
    r.stop.send(()).unwrap();
    r.second.await.unwrap().unwrap();
    other.stop().await.unwrap();
    w.check();
}

/// A stop waits an outage out while a turn runs. The second one does not, and that is no
/// failure either.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_second_stop_in_an_outage_ends_a_bridge_with_a_turn_well() {
    let w = W::new().await;
    let hub = w.h.p.hub.connect(&format!("bridge.{PLAYED_HOST}"));
    let hub = Away::over(std::sync::Arc::new(hub), false);
    let (signal, signals) = tokio::sync::mpsc::unbounded_channel();
    let next = |mut signals: tokio::sync::mpsc::UnboundedReceiver<()>| async move {
        signals.recv().await.map(|()| ((), signals))
    };
    let mut served = tokio::spawn(Bridge::serve_signals(
        std::sync::Arc::new(hub.clone()),
        w.h.opts.clone(),
        w.h.p.clock.now(),
        None,
        futures::stream::unfold(signals, next),
    ));
    w.h.ups(1).await;
    // An idle desk is released on the first stop. Keep the turn on
    // the desk whose renewal supplies the outage retries.
    w.roles.hold(1);
    w.h.send("long").await;
    w.h.state("busy", None).await;
    hub.at(|point, value| point == SEAT && value.is_object());
    w.h.p.clock.advance(chrono::Duration::seconds(31));
    // The desk's keeper is waiting for the hub.
    hub.fails(1).await;
    signal.send(()).unwrap();
    tokio::select! {
        ended = &mut served => panic!("the turn was not waited for: {ended:?}"),
        () = hub.stays(&w.h, 20) => {}
    }
    signal.send(()).unwrap();
    tokio::select! {
        ended = served => ended.unwrap().unwrap(),
        () = hub.stays(&w.h, 20) => panic!("the second stop waited for the hub"),
    }
}

/// Another bridge still ends its turns, so this one keeps `bridge.lock` as long as its own
/// turn runs, and lets go of its idle seats all the same.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_bridge_told_to_stop_beside_a_finishing_one_keeps_its_lock() {
    let w = W::new().await;
    let _finishing = finishing(&w.h);
    let hub = std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{PLAYED_HOST}")));
    let (stop, served) = w.h.serve_on(hub);
    w.h.ups(1).await;
    let (place, _) = running_turn(&w).await;
    stop.send(()).unwrap();
    for _ in 0..3 {
        beat_of(&w, &place, |_| true).await;
    }
    let free = |file: &str| {
        let file = std::fs::File::open(w.h.opts.data_dir.join(file)).unwrap();
        let free = file.try_lock().is_ok();
        if free {
            let _ = file.unlock();
        }
        free
    };
    assert!(!free("bridge.lock"));
    assert!(!seat_free(&w.h.opts.data_dir, "worker.impl.demo.12"));
    assert!(seat_free(&w.h.opts.data_dir, "desk"));
    served.abort();
}

/// Set how many processes this one's user may have for it to start another, and give what it
/// was: with 0 it starts none.
#[cfg(feature = "integration")]
fn processes(most: libc::rlim_t) -> libc::rlim_t {
    let mut now = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `now` is a valid rlimit to write into, and then this process's own limit.
    unsafe {
        assert_eq!(libc::getrlimit(libc::RLIMIT_NPROC, &mut now), 0);
        let was = std::mem::replace(&mut now.rlim_cur, most);
        assert_eq!(libc::setrlimit(libc::RLIMIT_NPROC, &now), 0);
        was
    }
}

/// hgl-ai#7576: the bridge stops while a turn waits for a process. The next one runs its note,
/// whatever seat it is for, and nothing says that there was a turn before. One that a `deliver`
/// let past a hold needs no other.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_stop_while_a_turn_waits_to_start_loses_no_note() {
    let name = "a_stop_while_a_turn_waits_to_start_loses_no_note";
    if !crate::alone(module_path!(), name).await {
        return;
    }
    for case in ["worker", "topic", "control", "delivered"] {
        let w = W::new().await;
        let hub = || std::sync::Arc::new(w.h.p.hub.connect(&format!("bridge.{PLAYED_HOST}")));
        let (stop, first) = w.h.serve_on(hub());
        w.h.ups(1).await;
        w.bind("impl", 1).await;
        w.h.state("idle", None).await;
        if case == "delivered" {
            let mut rules = worker_rules();
            rules["dispatch_hold"]["holds"] = json!([hold()]);
            w.h.change(rules).await;
            let held = |m: &Message| m.body["state"] == "held";
            let held = |hub: &MemoryHub| messages(hub, "evt.bridge.seat").iter().any(held);
            w.h.p.hub.until(held).await;
        }
        let most = processes(0);
        let place = match case {
            "worker" => w.assign("long").await,
            "topic" => w.h.send_task("long").await,
            _ => w.h.send("long").await,
        };
        if case == "delivered" {
            let item = ways::at("long", "none");
            ways::done(&w.h, "r1", ways::override_of("deliver", item)).await;
        }
        let key = "doc.bridge.note.long";
        let taken =
            |w: &hgl_ai_kit::hub::memory::Write| w.name == key && w.value["end"]["kind"] == "turn";
        w.h.p.hub.until(|hub| hub.writes().iter().any(taken)).await;
        stop.send(()).unwrap();
        first.await.unwrap().unwrap();
        let note = w.h.doc("doc.bridge.note.long").await;
        assert!(note.get("end").is_none(), "{case}: {note}");
        assert!(w.h.events("evt.bridge.turn").is_empty(), "{case}");
        let returned = |e: &Ev| matches!(e, Ev::Nak(_));
        assert!(w.h.p.hub.events(&place).iter().any(returned), "{case}");
        assert!(!w.h.p.hub.events(&place).contains(&Ev::Ack), "{case}");

        processes(most);
        let (stop, second) = w.h.serve_on(hub());
        w.h.ups(2).await;
        w.h.p.clock.advance(chrono::Duration::seconds(1));
        w.h.p
            .hub
            .until(|hub| hub.events(&place).contains(&Ev::Ack))
            .await;
        assert_eq!(w.roles.runs().len(), 1, "{case}");
        let turns = w.h.events("evt.bridge.turn");
        let phases: Vec<_> = turns.iter().map(|m| &m.body["phase"]).collect();
        assert_eq!(phases, ["started", "ended"], "{case}");
        assert_eq!(turns[1].body["outcome"], "clean", "{case}");
        assert!(w.h.doc(SEAT).await.get("again").is_none(), "{case}");
        stop.send(()).unwrap();
        second.await.unwrap().unwrap();
    }
}

/// The lock files of seats and trees that this process has open.
#[cfg(target_os = "linux")]
fn open_locks(data: &Path) -> Vec<String> {
    let seats = data.canonicalize().unwrap().join("seats");
    let open = std::fs::read_dir("/proc/self/fd").unwrap();
    let open = open.filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok());
    let open = open.filter(|path| path.parent() == Some(&seats));
    open.map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect()
}

/// It has its seat all the same (hgl-ai#8045).
#[cfg(feature = "integration")]
#[cfg(target_os = "linux")]
#[tokio::test(start_paused = true)]
async fn a_worker_that_waits_keeps_no_lock_file_open() {
    let mut w = W::new().await;
    let running = w.start().await;
    let (place, doc) = running_turn(&w).await;
    let data = w.h.opts.data_dir.clone();
    let name = "worker.impl.demo.12";
    let mut open = open_locks(&data);
    open.sort();
    let of_turn = [".lock", ".turns.lock", "=write.user.lock"];
    assert_eq!(open, of_turn.map(|end| format!("{}{end}", tree_lock())));
    assert!(!seat_free(&data, name));
    w.end_turn(&doc["turn"]["id"]).await;
    w.h.ack(&place).await;
    assert!(open_locks(&data).is_empty());
    assert!(!seat_free(&data, name));
    running.stop().await.unwrap();
    assert!(seat_free(&data, name));
    w.check();
}

/// The next one may be of an older version, as where a release is taken back: that one
/// looks at a seat's own file alone.
#[cfg(feature = "integration")]
#[tokio::test(start_paused = true)]
async fn a_bridge_that_leaves_has_the_own_file_of_a_seat_with_a_turn() {
    let mut w = W::new().await;
    let r = rolled(&w).await;
    let file = |name: &str| w.h.opts.data_dir.join(format!("seats/{name}.lock"));
    assert_eq!(probe_lock(&file("worker.impl.demo.12")), "locked");
    assert_eq!(probe_lock(&file(&tree_lock())), "locked");
    w.end_turn(&r.turn).await;
    w.h.ack(&r.place).await;
    r.first.await.unwrap().unwrap();
    assert_eq!(probe_lock(&file("worker.impl.demo.12")), "free");
    r.stop.send(()).unwrap();
    r.second.await.unwrap().unwrap();
    w.check();
}
