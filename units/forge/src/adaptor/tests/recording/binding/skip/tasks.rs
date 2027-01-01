//! The queues of several tasks, and of one that the settings no longer name.
use super::super::taken::record;
use super::stall::{bound, deferred};
use super::*;

fn cursor(repo: &str) -> String {
    format!("doc.forge.retry.{}", crate::fact::digest(&(repo, 12)))
}

fn ready_checks(health: &Value) -> Vec<Value> {
    let checks = health["value"]["checks"].as_array().unwrap().iter();
    let ready = |c: &&Value| c["name"].as_str().unwrap().starts_with("ready-");
    checks.filter(ready).cloned().collect()
}
use super::super::transitions::at;
use hgl_ai_kit::ScriptedClock;

async fn past(hub: &Arc<dyn Hub>, id: &str) {
    let mut held = hub
        .doc_watch(&format!("doc.forge.stuck.{id}"))
        .await
        .unwrap();
    while held.next().await.unwrap().unwrap().value["hold"] != "past" {}
}

/// The slot is from before it kept the place, which the original has.
#[tokio::test(start_paused = true)]
async fn an_older_queued_ready_of_an_ended_life_is_refused_on_the_same_host() {
    let (bus, _) = MemoryHub::scripted();
    let state = unavailable(&bus);
    let ingress = start(&bus, &state);
    let hub = ingress.hub.clone();
    let running = deferred(&bus, &ingress, &["blocked"]).await;
    running.stop().await.unwrap();
    let slot = format!("{}.0", cursor("demo"));
    let mut work = hub.doc_get(&slot).await.unwrap().unwrap();
    let place = work.value.as_object_mut().unwrap().remove("place");
    assert!(place.is_some());
    hub.doc_update(&slot, work.value, work.revision)
        .await
        .unwrap();
    super::super::life::reopen(&bus, "host-a").await;
    state.lock().unwrap().unavailable = false;
    let restarted = start(&bus, &state);
    let workers = ready::workers(&restarted);
    past(&hub, "blocked").await;
    drop(workers);
    assert_eq!(state.lock().unwrap().posts, 0);
    let events = super::super::refused::events(&bus);
    assert_eq!(events.len(), 1);
    let line = events[0].body["line"].as_str().unwrap();
    assert!(line.contains("before demo#12 was opened again"), "{line}");
}

#[tokio::test(start_paused = true)]
async fn a_claimed_task_without_a_row_waits_and_can_be_skipped() {
    let (bus, _) = MemoryHub::scripted();
    setup(&bus);
    let state = Arc::new(StdMutex::new(Forge {
        delay_commit: true,
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    let hub = ingress.hub.clone();
    let running = deferred(&bus, &ingress, &["blocked", "behind"]).await;
    running.stop().await.unwrap();
    assert_eq!(state.lock().unwrap().posts, 1);

    let restarted = unlisted(&bus, &state);
    let running = serve(&restarted).await;
    let mut held = hub.doc_watch("doc.forge.stuck.blocked").await.unwrap();
    let mut behind = hub.doc_watch("doc.forge.stuck.behind").await.unwrap();
    let workers = ready::workers(&restarted);
    while held.next().await.unwrap().unwrap().value["why"]
        != "the repository has no row in the settings"
    {}
    let checks = ready_checks(&ask(&bus, "health").await);
    assert_eq!(checks.len(), 1, "{checks:?}");
    assert_eq!(checks[0]["name"], "ready-demo-12");
    assert_eq!(checks[0]["level"], "fail");
    assert!(checks[0].to_string().contains("[[forge.ready]] row back"));
    assert_eq!(ask(&bus, "skip").await["state"], "done");
    assert_eq!(behind.next().await.unwrap().unwrap().value["hold"], "stuck");
    // Without a row nothing says which paths the task may change.
    assert_eq!(ask(&bus, "unskip").await["state"], "refused");
    assert_eq!((state.lock().unwrap().posts, bound(&bus)), (1, 0));
    running.stop().await.unwrap();
    drop(workers);

    // The row is back, and the first create has arrived.
    {
        let mut f = state.lock().unwrap();
        let pull = f.in_flight.take().unwrap();
        f.pulls.push(pull);
    }
    let listed = start(&bus, &state);
    let running = serve(&listed).await;
    let workers = ready::workers(&listed);
    past(&hub, "behind").await;
    assert_eq!(ask(&bus, "unskip").await["state"], "done");
    assert_eq!((state.lock().unwrap().posts, bound(&bus)), (1, 2));
    running.stop().await.unwrap();
    drop(workers);
}

async fn send_to(bus: &MemoryHub, repo: &str, id: &str) {
    let about = About {
        repo: Some(repo.into()),
        issue: Some(12),
        head: Some(HEAD.into()),
        ..Default::default()
    };
    let ready = Draft::new(ready::SUBJECT, json!({"text":id,"branch":BRANCH}))
        .id(id)
        .about(about)
        .from_parts(worker(repo, 12), "implementor");
    bus.connect("bridge.host-a").publish(ready).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_stuck_task_does_not_hold_another_also_after_a_restart() {
    for restart in [false, true] {
        let (bus, _) = MemoryHub::scripted();
        let demo = unavailable(&bus);
        let other = Arc::new(StdMutex::new(Forge {
            unavailable: true,
            ..Default::default()
        }));
        let mut ingress = two_repos(&bus, &demo, &other);
        let hub = ingress.hub.clone();
        let mut running = serve(&ingress).await;
        send_to(&bus, "demo", "blocked").await;
        send_to(&bus, "other", "healthy").await;
        let status = running
            .wait(|s| s.handled.len() == 2 || s.stuck.is_some())
            .await;
        assert!(status.stuck.is_none(), "{status:?}");
        if restart {
            running.stop().await.unwrap();
            ingress = two_repos(&bus, &demo, &other);
            running = serve(&ingress).await;
        }
        assert_eq!(ready_checks(&ask(&bus, "health").await).len(), 2);
        other.lock().unwrap().unavailable = false;
        let mut advanced = hub.doc_watch(&cursor("other")).await.unwrap();
        let workers = ready::workers(&ingress);
        assert_eq!(advanced.next().await.unwrap().unwrap().value, 1);
        assert_eq!(other.lock().unwrap().posts, 1);
        assert_eq!(demo.lock().unwrap().posts, 0);
        let checks = ready_checks(&ask(&bus, "health").await);
        assert_eq!(checks.len(), 1, "{checks:?}");
        assert_eq!(checks[0]["name"], "ready-demo-12");
        running.stop().await.unwrap();
        drop(workers);
    }
}

#[tokio::test(start_paused = true)]
async fn a_slot_that_cannot_be_read_is_named_and_holds_its_own_task_only() {
    let (bus, _) = MemoryHub::scripted();
    let demo = unavailable(&bus);
    let other = Arc::new(StdMutex::new(Forge {
        unavailable: true,
        ..Default::default()
    }));
    let hub: Arc<dyn Hub> = Arc::new(bus.connect(ROLE));
    // As the version before the slot named its task.
    let key = cursor("demo");
    let old = json!({"assignment":"a","id":"old","head":HEAD,"pr":null});
    hub.doc_create(&format!("{key}.0"), old).await.unwrap();
    let ingress = two_repos(&bus, &demo, &other);
    let mut running = serve(&ingress).await;
    let checks = ready_checks(&ask(&bus, "health").await);
    assert_eq!(checks.len(), 1, "{checks:?}");
    assert!(checks[0].to_string().contains(&key));

    // A new Ready of that task waits behind it, and the kit goes on.
    send_to(&bus, "demo", "behind").await;
    send_to(&bus, "other", "healthy").await;
    let status = running
        .wait(|s| s.handled.len() == 2 || s.stuck.is_some())
        .await;
    assert!(status.stuck.is_none(), "{status:?}");
    let slot = hub.doc_get(&format!("{key}.1")).await.unwrap().unwrap();
    assert_eq!(slot.value["id"], "behind");
    assert_eq!(slot.value["repo"], "demo");
    assert_eq!(slot.value["issue"], 12);
    assert_eq!(slot.value["branch"], BRANCH);
    other.lock().unwrap().unavailable = false;
    let workers = ready::workers(&ingress);
    past(&hub, "healthy").await;
    assert_eq!(other.lock().unwrap().posts, 1);
    assert_eq!(demo.lock().unwrap().posts, 0);
    let checks = ready_checks(&ask(&bus, "health").await);
    assert!(checks.iter().any(|c| c["name"] == "ready-demo-12"));
    running.stop().await.unwrap();
    drop(workers);
}

/// The task's worker changes while its Ready waits for the forge.
async fn waited(change: impl FnOnce(&mut Value)) -> (usize, Vec<Value>, Vec<Value>) {
    let (bus, _) = MemoryHub::scripted();
    let state = unavailable(&bus);
    let ingress = start(&bus, &state);
    let running = deferred(&bus, &ingress, &["blocked"]).await;
    record(&bus, change).await;
    state.lock().unwrap().unavailable = false;
    let workers = ready::workers(&ingress);
    past(&ingress.hub, "blocked").await;
    let health = ask(&bus, "health").await;
    running.stop().await.unwrap();
    drop(workers);
    let checks = health["value"]["checks"].as_array().unwrap().iter();
    let ready = checks.filter(|c| c["name"] == "ready").cloned().collect();
    let posts = state.lock().unwrap().posts;
    let events = super::super::refused::events(&bus).into_iter();
    (posts, ready, events.map(|event| event.body).collect())
}

#[tokio::test(start_paused = true)]
async fn a_ready_whose_task_moved_to_another_host_while_it_waited_is_taken() {
    let (posts, ready, events) = waited(|doc| {
        let bindings = doc["bindings"].as_array_mut().unwrap();
        bindings.push(json!({"number":2,"host":"host-b"}));
    })
    .await;
    assert_eq!((posts, &ready[0]["level"]), (1, &json!("ok")));
    assert!(events.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_ready_whose_worker_was_cleared_while_it_waited_is_refused_and_shown() {
    let (posts, ready, events) = waited(|doc| doc["cleared"] = json!(true)).await;
    assert_eq!((posts, &ready[0]["level"]), (0, &json!("warn")));
    assert!(ready[0].to_string().contains("impl-demo#12 was cleared"));
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["ready"], "blocked");
    assert_eq!(events[0]["cause"], "unbound");
}

#[tokio::test(start_paused = true)]
async fn health_says_what_a_pending_ready_waits_for() {
    let (bus, _) = MemoryHub::scripted();
    setup(&bus);
    let state = Arc::new(StdMutex::new(Forge {
        unseen: true,
        late_branch: true,
        ..Default::default()
    }));
    let ingress = start(&bus, &state);
    let running = deferred(&bus, &ingress, &["blocked"]).await;
    let mut held = ingress
        .hub
        .doc_watch("doc.forge.stuck.blocked")
        .await
        .unwrap();
    let workers = ready::workers(&ingress);
    let why = loop {
        let doc = held.next().await.unwrap().unwrap();
        let why = doc.value["why"].as_str().unwrap().to_owned();
        if why.contains("has no push of branch") {
            break why;
        }
    };
    let checks = ready_checks(&ask(&bus, "health").await);
    assert_eq!(checks.len(), 1, "{checks:?}");
    assert_eq!(
        checks[0]["detail"],
        format!("Ready blocked is pending: {why}")
    );
    assert_eq!(ask(&bus, "skip").await["state"], "done");
    running.stop().await.unwrap();
    drop(workers);
}

#[tokio::test(start_paused = true)]
async fn an_unskip_passes_a_refusal_that_the_hub_did_not_take() {
    let saved = "doc.forge.refused.blocked";
    for (name, after, taken) in [
        ("evt.forge.refused", 0, false),
        // The event is taken, and the mark of that is lost.
        (saved, 1, true),
        // Only the last step of the refusal is missing.
        ("doc.forge.stuck.blocked", 2, true),
    ] {
        let (bus, _) = MemoryHub::scripted();
        let state = unavailable(&bus);
        let ingress = start(&bus, &state);
        let hub = ingress.hub.clone();
        let running = deferred(&bus, &ingress, &["blocked"]).await;
        {
            let mut f = state.lock().unwrap();
            f.unavailable = false;
            f.issue["labels"] = json!([]);
        }
        bus.cut(name, after);
        // The step that is cut puts the record back for a skip.
        let mut held = hub.doc_watch("doc.forge.stuck.blocked").await.unwrap();
        let workers = ready::workers(&ingress);
        while held.next().await.unwrap().unwrap().value["hold"] != "trying" {}
        while held.next().await.unwrap().unwrap().value["hold"] != "stuck" {}
        let events = super::super::refused::events(&bus);
        assert_eq!(events.len(), usize::from(taken), "{name}");
        let refusal = hub.doc_get(saved).await.unwrap().unwrap().value;
        assert_eq!(refusal["sent"], name == "doc.forge.stuck.blocked");
        assert_eq!(ask(&bus, "skip").await["state"], "done");
        state.lock().unwrap().issue["labels"] = json!([{"name":"unit:demo"}]);
        let state_of = ask(&bus, "unskip").await["state"].clone();
        assert_eq!(state_of, if taken { "refused" } else { "done" }, "{name}");
        assert_eq!(bound(&bus), usize::from(!taken), "{name}");
        running.stop().await.unwrap();
        drop(workers);
    }
}

// The adaptor stops between the publication and the move of the queue's cursor, and
// the settings change before the start.
#[tokio::test(start_paused = true)]
async fn a_published_ready_at_the_front_is_done_also_without_its_row() {
    for change in ["no row", "followed", "no repository"] {
        let (bus, _) = MemoryHub::scripted();
        let state = unavailable(&bus);
        let ingress = start(&bus, &state);
        let hub = ingress.hub.clone();
        let key = cursor("demo");
        // So that the gate sees also the write that fails.
        hub.doc_create(&key, json!(0)).await.unwrap();
        let running = deferred(&bus, &ingress, &["blocked"]).await;
        running.stop().await.unwrap();
        state.lock().unwrap().unavailable = false;
        bus.cut(&key, 0);
        let failed = bus.gate(&format!("wrote:{key}"));
        let workers = ready::workers(&ingress);
        failed.reached().await;
        drop(workers);
        assert_eq!(hub.doc_get(&key).await.unwrap().unwrap().value, 0);
        assert_eq!(bound(&bus), 1);

        let mut restarted = start(&bus, &state);
        let changed = Arc::get_mut(&mut restarted).unwrap();
        match change {
            "no row" => changed.rows = rows(&[]),
            "followed" => changed.rows = following(&["demo"]),
            _ => changed.repos.clear(),
        }
        let mut held = hub.doc_watch("doc.forge.stuck.blocked").await.unwrap();
        assert_eq!(held.next().await.unwrap().unwrap().value["hold"], "past");
        let workers = ready::workers(&restarted);
        // It is taken up once, and does not go back to wait.
        assert_eq!(held.next().await.unwrap().unwrap().value["hold"], "stuck");
        let next = held.next().await.unwrap().unwrap().value;
        assert_eq!(next["hold"], "past", "{change}: {next}");
        assert_eq!(bound(&bus), 1, "{change}");
        assert!(super::super::refused::events(&bus).is_empty());
        drop(workers);
    }
}

#[tokio::test(start_paused = true)]
async fn health_says_what_ends_a_wait_before_the_attempt() {
    let (bus, clock) = MemoryHub::scripted();
    let state = unavailable(&bus);
    let ingress = start(&bus, &state);
    let running = deferred(&bus, &ingress, &["blocked"]).await;
    running.stop().await.unwrap();

    let mut restarted = start(&bus, &state);
    let faults = Arc::new(fault::FailReads::new(restarted.hub.clone()));
    let original = "doc.forge.deferred.blocked".to_owned();
    faults.reads.lock().unwrap().push_back(original);
    Arc::get_mut(&mut restarted).unwrap().hub = faults.clone();
    let running = serve(&restarted).await;
    let mut held = faults.doc_watch("doc.forge.stuck.blocked").await.unwrap();
    let workers = ready::workers(&restarted);
    faults.failed.notified().await;
    let detail = async || {
        let checks = ready_checks(&ask(&bus, "health").await);
        assert_eq!(checks.len(), 1, "{checks:?}");
        checks[0]["detail"].as_str().unwrap().to_owned()
    };
    let hub = "a record on the hub could not be read or written";
    let early = detail().await;
    assert!(early.contains(hub), "{early}");

    // The next attempt gets as far as the forge, and its reason takes over.
    clock.advance(chrono::Duration::seconds(1));
    let why = loop {
        let doc = held.next().await.unwrap().unwrap();
        let why = doc.value["why"].as_str().unwrap().to_owned();
        if why.contains("the forge gave no usable answer") {
            break why;
        }
    };
    assert_eq!(detail().await, format!("Ready blocked is pending: {why}"));
    running.stop().await.unwrap();
    drop(workers);
}

#[tokio::test(start_paused = true)]
async fn a_ready_that_this_version_cannot_read_can_be_skipped() {
    let (bus, _) = MemoryHub::scripted();
    let state = unavailable(&bus);
    let ingress = start(&bus, &state);
    let hub = ingress.hub.clone();
    let running = deferred(&bus, &ingress, &["blocked", "behind"]).await;
    // As another version could have saved it.
    let slot = format!("{}.0", cursor("demo"));
    let doc = hub.doc_get(&slot).await.unwrap().unwrap();
    assert_eq!(doc.value["id"], "blocked");
    let other = json!({"id":"blocked","shape":"of another version"});
    hub.doc_update(&slot, other, doc.revision).await.unwrap();
    state.lock().unwrap().unavailable = false;
    let mut held = hub.doc_watch("doc.forge.stuck.blocked").await.unwrap();
    let workers = ready::workers(&ingress);
    while !held.next().await.unwrap().unwrap().value["why"]
        .as_str()
        .is_some_and(|why| why.contains("another version"))
    {}
    let checks = ready_checks(&ask(&bus, "health").await);
    assert_eq!(checks.len(), 1, "{checks:?}");
    let fix = checks[0]["fix"].as_str().unwrap();
    assert!(
        fix.contains("`hgl-ai forge override skip blocked --reason TEXT`"),
        "{fix}"
    );
    assert_eq!(bound(&bus), 0);
    assert_eq!(ask(&bus, "skip").await["state"], "done");
    past(&hub, "behind").await;
    assert_eq!(bound(&bus), 1);
    running.stop().await.unwrap();
    drop(workers);
}

/// The Ready `id` waits: its webhook is lost, and neither history shows the push to NEXT.
async fn unproved(id: &str) -> (MemoryHub, ScriptedClock, Pushed, Running) {
    let (bus, clock) = MemoryHub::scripted();
    setup(&bus);
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = start(&bus, &state);
    let mut running = serve(&ingress).await;
    send(&bus, "opens").await;
    running.wait(|s| s.handled.len() == 1).await;
    assert_eq!(bound(&bus), 1);
    at(&ingress, &state, NEXT);
    send_at(&bus, id, NEXT).await;
    running.wait(|s| s.handled.len() == 2).await;
    assert!(told(&bus).is_empty());
    (bus, clock, (state, ingress), running)
}

type Pushed = (Arc<StdMutex<Forge>>, Arc<Ingress>);

/// The Ready and the addressee of each refusal.
fn told(bus: &MemoryHub) -> Vec<(Value, Value)> {
    let events = super::super::refused::events(bus).into_iter();
    let told = events.map(|e| (e.body["ready"].clone(), e.body["to"].clone()));
    told.collect()
}

fn both(id: &str) -> [(Value, Value); 2] {
    ["operator", "worker"].map(|to| (json!(id), json!(to)))
}

#[tokio::test(start_paused = true)]
async fn worker_and_operator_are_told_once_of_a_ready_that_stays_unproved() {
    let (bus, clock, (state, ingress), mut running) = unproved("waits").await;
    clock.advance(chrono::Duration::seconds(300));
    let workers = ready::workers(&ingress);
    past(&ingress.hub, "waits").await;
    assert_eq!(told(&bus), both("waits"));
    for event in &super::super::refused::events(&bus) {
        let head = event.env.about.as_ref().unwrap().head.as_deref();
        assert_eq!(head, Some(NEXT));
        assert!(event.body.get("both").is_none());
        let line = event.body["line"].as_str().unwrap();
        for part in [NEXT, "push a distinct commit, then ask Ready again"] {
            assert!(line.contains(part), "{line}");
        }
    }

    // What it asks for helps, and nothing more is told.
    const LAST: &str = "ffffffffffffffffffffffffffffffffffffffff";
    at(&ingress, &state, LAST);
    {
        let mut f = state.lock().unwrap();
        f.first_push();
        f.timeline.as_array_mut().unwrap().push(push(83, LAST));
        f.ref_updates.push(LAST);
    }
    send_at(&bus, "helps", LAST).await;
    running.wait(|s| s.handled.len() == 3).await;
    assert_eq!(bound(&bus), 2);
    assert_eq!(told(&bus).len(), 2);
    running.stop().await.unwrap();
    drop(workers);
}

// The bridge gives the same head again before the first Ready is refused. The
// coordinator hears only of the newest, so that one is told at once (hgl-ai#7278).
#[tokio::test(start_paused = true)]
async fn a_repeated_ready_waits_no_second_time_for_an_unproved_head() {
    let (bus, clock, (_state, ingress), mut running) = unproved("waits").await;
    clock.advance(chrono::Duration::seconds(299));
    send_at(&bus, "repeats", NEXT).await;
    running.wait(|s| s.handled.len() == 3).await;
    assert!(told(&bus).is_empty());
    clock.advance(chrono::Duration::seconds(1));
    let workers = ready::workers(&ingress);
    for id in ["waits", "repeats"] {
        past(&ingress.hub, id).await;
    }
    let first = [both("waits"), both("repeats")].concat();
    assert_eq!(told(&bus), first);

    // Who asks after the answer begins anew, and both are told again.
    send_at(&bus, "later", NEXT).await;
    running.wait(|s| s.handled.len() == 4).await;
    assert_eq!(told(&bus), first);
    let mut wait = waits(&ingress.hub).await;
    while wait.next().await.unwrap().unwrap().value["ready"] != "later" {}
    clock.advance(chrono::Duration::seconds(300));
    past(&ingress.hub, "later").await;
    let later = both("later").to_vec();
    assert_eq!(told(&bus), [first, later].concat());
    running.stop().await.unwrap();
    drop(workers);
}

/// The saved waits of the one task here.
async fn waits(hub: &Arc<dyn Hub>) -> hgl_ai_kit::Revisions {
    let keys = hub.doc_keys("doc.forge.unproved.").await.unwrap();
    let [key] = &keys[..] else {
        panic!("not one: {keys:?}");
    };
    hub.doc_watch(key).await.unwrap()
}

// The controller has its answer, and the worker's is lost on the way. It follows whatever
// the settings say by then.
#[tokio::test(start_paused = true)]
async fn an_unskip_passes_no_refusal_of_which_one_event_went_out() {
    for change in ["unchanged", "retired", "other writer"] {
        let (bus, clock, (state, ingress), running) = unproved("blocked").await;
        bus.cut("evt.forge.refused", 1);
        clock.advance(chrono::Duration::seconds(300));
        let held = ingress.hub.doc_watch("doc.forge.stuck.blocked").await;
        let mut held = held.unwrap();
        let workers = ready::workers(&ingress);
        while held.next().await.unwrap().unwrap().value["hold"] != "trying" {}
        while held.next().await.unwrap().unwrap().value["hold"] != "stuck" {}
        assert_eq!(told(&bus), both("blocked")[..1]);
        assert_eq!(ask(&bus, "skip").await["state"], "done");
        running.stop().await.unwrap();
        drop(workers);

        // The forge has the push by now.
        state.lock().unwrap().first_push();
        let mut restarted = start(&bus, &state);
        reconfigure(&mut restarted, change);
        let running = serve(&restarted).await;
        for _ in 0..2 {
            assert_eq!(ask(&bus, "unskip").await["state"], "refused", "{change}");
            assert_eq!(told(&bus), both("blocked"), "{change}");
        }
        assert_eq!(bound(&bus), 1);
        running.stop().await.unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn startup_retires_only_consumed_slots_and_keeps_unskip_sources() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect(ROLE);
    let key = cursor("demo");
    let source = "doc.forge.deferred.old";
    hub.doc_create(source, json!({"id":"old"})).await.unwrap();
    hub.doc_create(&key, json!(1)).await.unwrap();
    for seq in [0, 1] {
        hub.doc_create(&format!("{key}.{seq}"), json!({"id":seq}))
            .await
            .unwrap();
    }
    let ingress = receiver(&bus);
    ready::load(&ingress).await.unwrap();
    assert!(hub.doc_get(&format!("{key}.0")).await.unwrap().is_none());
    assert!(hub.doc_get(&format!("{key}.1")).await.unwrap().is_some());
    assert!(hub.doc_get(source).await.unwrap().is_some());
    assert_eq!(hub.doc_get(&key).await.unwrap().unwrap().value, 1);
}

#[tokio::test(start_paused = true)]
async fn migrating_consumed_ready_slots_writes_only_the_migration_flag() {
    let (bus, _) = MemoryHub::scripted();
    let hub = bus.connect(ROLE);
    for id in 0..64 {
        let key = cursor(&format!("repo-{id}"));
        hub.doc_create(&key, json!(1)).await.unwrap();
        hub.doc_create(&format!("{key}.0"), json!({"id":id}))
            .await
            .unwrap();
    }
    let before = bus.writes().len();
    ready::load(&receiver(&bus)).await.unwrap();
    let bytes: usize = bus
        .writes()
        .iter()
        .skip(before)
        .map(|write| serde_json::to_vec(&write.value).unwrap().len())
        .sum();
    assert_eq!(bytes, b"true".len());
    let left = hub.doc_keys("doc.forge.retry.").await.unwrap();
    assert_eq!(left.len(), 64);
    assert!(left.iter().all(|key| !key.ends_with(".0")));
}
