//! hgl-ai#6569: tree's list of the checkouts, and the checkout of a build itself, hold up no
//! request.
use super::*;
use std::sync::mpsc;
use tokio::sync::oneshot;

type Hook = Mutex<Option<Box<dyn FnOnce() + Send>>>;

/// The next command of tree with `hook` says that it runs, and then waits.
fn hold(hook: &Hook) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
    let (begun, begins) = oneshot::channel();
    let (go, going) = mpsc::channel();
    *hook.lock().unwrap() = Some(Box::new(move || {
        let _ = begun.send(());
        let _ = going.recv();
    }));
    (begins, go)
}

#[tokio::test(start_paused = true)]
async fn requests_are_answered_during_a_slow_list_and_before_the_build_has_its_checkout() {
    let (memory, _) = fleet();
    let site = Site::scripted(&memory, LINUX).await;
    let script = site.worker.lane.cfg.script.clone().unwrap();
    let h = site.h.as_ref();
    log_fixture(&site.worker.lane.cfg.root, h, b"abcdef").await;
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    site.worker.slots.first_look().await;
    let service = site.serve().await;
    let asker = memory.connect("bridge.host-a");
    let accepted = async |id: &str| {
        let mut ask = ready(id).id(id);
        ask.body["id"] = id.into();
        let until = asker.clock().now() + chrono::Duration::seconds(60);
        let answer = reply(asker.request(ask, until).await);
        assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
    };
    let tester = memory.connect("tester");
    let piece = async |id: &str| {
        let body = json!({"id":FIRST,"step":"artifacts/check/report","bytes":"0-3"});
        let until = tester.clock().now() + chrono::Duration::seconds(60);
        let ask = Draft::new("req.builder.artifact", body).id(id);
        let answer = reply(tester.request(ask, until).await);
        assert_eq!(answer.body["state"], "done", "{}", answer.body);
        let data = answer.body["value"]["data"].as_str().unwrap();
        assert_eq!(STANDARD.decode(data).unwrap(), b"rep");
    };

    // The list of the owner's own loop, as after a wake of the queue.
    let (lists, list) = hold(&script.list);
    owner::replace(h, &owner::late_doc(LINUX), json!({}))
        .await
        .unwrap();
    lists.await.unwrap();
    // The build then waits for its checkout, and other requests do not.
    let (makes, make) = hold(&script.make);
    accepted(SECOND).await;
    piece("beside-a-list").await;
    makes.await.unwrap();
    let row = get(h, SECOND).await.unwrap().value;
    assert!(pending(&row), "{row}");
    accepted(THIRD).await;
    piece("beside-a-checkout").await;

    list.send(()).unwrap();
    make.send(()).unwrap();
    service.stop().await.unwrap();
    ownership.abort();
}

async fn accepted_beside_tree(memory: &MemoryHub, site: &Site) {
    let bridge = memory.connect("bridge.host-a");
    let until = bridge.clock().now() + chrono::Duration::seconds(60);
    let answer = reply(bridge.request(ready(SECOND).host(LINUX), until).await);
    assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
    let saved = get(site.h.as_ref(), SECOND).await.unwrap().value;
    assert_eq!(saved["issue"], 12);
    assert_eq!(saved["status"], "queued");
}

/// hgl-ai#6661: the old removal of task 13 is inside tree. The service still
/// accepts task 12, and tree sees the new opening before acting on the old one.
#[tokio::test(start_paused = true)]
async fn a_run_is_accepted_during_an_end_and_the_new_opening_survives() {
    let (memory, clock) = fleet();
    let site = Site::scripted(&memory, LINUX).await;
    site.control("draining").await;
    let h = site.h.as_ref();
    had_place(h, LINUX, "demo", 13).await;
    let script = site.worker.lane.cfg.script.clone().unwrap();
    script.tree.lock().unwrap().place = Some(crate::lane::scripted::Place {
        opening: Some("first".into()),
        ..Default::default()
    });
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    site.worker.slots.first_look().await;
    let mut service = site.serve().await;
    clock.advance(chrono::Duration::seconds(2));
    let evt = h.stream_state(landing::EVT).await.unwrap();
    let mut end = decided((&memory, h), "closed", ("demo", 13), evt.last + 1).await;
    end.body["trigger_evt_created"] = json!(evt.created);
    end.body["rule"] = "end".into();
    end.body["to"] = Value::Null;
    end.body["reason"] = "task ended".into();
    end.body["candidates"] = json!([]);
    let (begins, release) = hold(&script.remove);
    memory.inject(landing::EVT, end.encode());
    let handled = |s: &hgl_ai_kit::Status| {
        s.stuck.is_some() || s.handled.iter().any(|(_, id, _)| id == &end.env.id)
    };
    let status = service.wait(handled).await;
    assert!(
        status
            .handled
            .iter()
            .any(|(_, id, result)| id == &end.env.id && *result == Handled::Done),
        "{status:?}"
    );
    begins.await.unwrap();
    let mut retry = Box::pin(site.worker.resume_landings(h));
    assert!(retry.as_mut().now_or_never().is_none());
    assert!(site.worker.cleanup.try_lock().is_err());
    // Even another delivery needing the same lock for cleanup cannot
    // block admission. It must save its half and leave removal to the owner.
    end.env.id = "replayed-end".into();
    memory.inject(landing::EVT, end.encode());
    service
        .wait(|s| s.handled.iter().any(|(_, id, _)| id == "replayed-end"))
        .await;
    accepted_beside_tree(&memory, &site).await;

    let seen = h.stream_state(landing::EVT).await.unwrap().last;
    let mut new = record(THIRD, "running");
    new["issue"] = 13.into();
    new["admitted"] = json!({"evt":evt.created,"seen":seen});
    new["openings"][LINUX] = json!({"id":"second","evt":evt.created,"seen":seen});
    h.doc_create(&key(THIRD), new).await.unwrap();
    {
        let mut tree = script.tree.lock().unwrap();
        let place = tree.place.as_mut().unwrap();
        place.opening = Some("second".into());
        place.unpushed = true;
    }
    release.send(()).unwrap();
    retry.await.unwrap();
    service.stop().await.unwrap();
    site.worker.quiesce();
    ownership.abort();
    site.worker.drained().await;
    let name = landing::landing(h, "demo", 13);
    assert_eq!(h.doc_get(&name).await.unwrap().unwrap().value["done"], true);
    let saved = get(h, THIRD).await.unwrap().value;
    assert_eq!(saved["status"], "running");
    assert!(saved["gone"].is_null());
    let tree = script.tree.lock().unwrap();
    let place = tree.place.as_ref().unwrap();
    assert_eq!(place.opening.as_deref(), Some("second"));
    assert!(place.unpushed && tree.removed.is_empty());
}

/// Cancelling the override's waiter must not let the owner issue another
/// removal while the first blocking command still runs.
#[tokio::test(start_paused = true)]
async fn a_second_stop_keeps_automatic_cleanup_behind_a_held_override() {
    let (memory, _) = fleet();
    let site = Site::scripted(&memory, LINUX).await;
    let h = site.h.as_ref();
    let worker = &site.worker;
    let script = worker.lane.cfg.script.as_ref().unwrap();
    had_place(h, LINUX, "demo", 12).await;
    let end = ended_with(h, 9, json!([])).await;
    worker.queue_landing(h, "demo", 12, end).await.unwrap();
    let (begins, release) = hold(&script.remove);
    let body = json!({"way":"tree-remove","item":{"id":"host-a=demo=13","host":LINUX},
        "reason":"save"});
    let ask = message(&body);
    let ov = serde_json::from_value(body).unwrap();
    assert!(
        worker
            .tree_override(site.h.clone(), &ask, &ov)
            .await
            .is_none()
    );
    begins.await.unwrap();
    worker.end_running();
    worker.finish_tree_overrides().await;
    assert!(worker.cleanup.try_lock().is_err());
    let mut automatic = Box::pin(worker.remove_saved(h));
    assert!(automatic.as_mut().now_or_never().is_none());
    assert!(script.tree.lock().unwrap().removed.is_empty());
    release.send(()).unwrap();
    automatic.await;
    let tree = script.tree.lock().unwrap();
    assert_eq!(
        tree.removed,
        ["host-a=demo=13 --salvage --id ask", "host-a=demo=12"]
    );
}

// Play the checkout of main without fetching the recipe from a repository.
struct TreeAdmin(Arc<Lane>);

impl Admin for TreeAdmin {
    fn remove_place(&self, key: &str, id: &str, life: Option<u64>) -> Result<Value> {
        self.0.remove_place(key, id, life)
    }

    fn refresh(&self, repo: &str, _: &str) -> Result<()> {
        let ask = json!({"kind":"main","repo":repo});
        self.0.tree("make", &[], Some(ask))?;
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn a_run_is_accepted_while_each_tree_override_waits_for_its_reply() {
    for way in ["tree-remove", "recipe"] {
        let (memory, clock) = fleet();
        memory.only("req.builder.override", &["operator"]);
        let mut site = Site::scripted(&memory, LINUX).await;
        site.control("draining").await;
        let lane = site.worker.lane.clone();
        let script = lane.cfg.script.clone().unwrap();
        site.worker = site.worker.with_admin(Arc::new(TreeAdmin(lane)));
        let mut service = site.serve().await;
        let (item, hook) = if way == "tree-remove" {
            (json!({"id":"host-a=demo=13","host":LINUX}), &script.remove)
        } else {
            (json!({"id":"demo","repo":"demo"}), &script.make)
        };
        let (begins, release) = hold(hook);
        let op = memory.connect("operator");
        let until = op.clock().now() + chrono::Duration::minutes(5);
        let body = json!({"way":way,"item":item,"reason":"test"});
        let ask = Draft::new("req.builder.override", body)
            .v(2)
            .host(LINUX)
            .id(way);
        let mut pending = op.request(ask, until);
        tokio::select! {
            answer = &mut pending => panic!("early {way} answer: {answer:?}"),
            begun = begins => begun.unwrap(),
        }
        accepted_beside_tree(&memory, &site).await;
        service.wait(|s| !s.deferred.is_empty()).await;
        clock.advance(chrono::Duration::seconds(30));
        service.wait(|s| s.deferred.len() >= 2).await;
        assert!(pending.as_mut().now_or_never().is_none());
        let outcome = site.worker.tree_overrides.lock().unwrap()[way]
            .answer
            .clone();
        release.send(()).unwrap();
        assert!(matches!(outcome.await, WayOutcome::Done(_)));
        clock.advance(chrono::Duration::seconds(30));
        let answer = reply(pending.await);
        assert_eq!(answer.body["state"], "done", "{}", answer.body);
        service.stop().await.unwrap();
        site.worker.quiesce();
        site.worker.drained().await;
        let tree = script.tree.lock().unwrap();
        assert_eq!(tree.removed.len() + tree.makes.len(), 1);
    }
}

/// The first list of a start took minutes, and meanwhile the host counted as away. An ended
/// build of the former start still has the checkout that the new one asks for.
#[tokio::test(start_paused = true)]
async fn a_start_gives_its_sign_and_takes_requests_while_its_first_list_runs() {
    let (memory, _) = fleet();
    let site = Site::scripted(&memory, LINUX).await;
    let script = site.worker.lane.cfg.script.clone().unwrap();
    let h = site.h.as_ref();
    let mut former = record(FIRST, "running");
    former["issue"] = 12.into();
    former["taking_tree"] = true.into();
    h.doc_create(&key(FIRST), former).await.unwrap();
    let place = format!("{LINUX}=demo=12");
    script.tree.lock().unwrap().list = Some(json!([{"host":LINUX,"key":place,"path":"src",
        "user":{"kind":"build","build":FIRST}}]));

    let (lists, list) = hold(&script.list);
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    lists.await.unwrap();
    let mut signs = h
        .doc_watch(&format!("doc.builder.sign.{LINUX}"))
        .await
        .unwrap();
    let service = site.serve().await;
    site.worker.admit();
    let sign = signs.next().await.unwrap().unwrap().value;
    assert_eq!(sign["runs"], true, "{sign}");

    let (makes, make) = hold(&script.make);
    let asker = memory.connect("bridge.host-a");
    let mut ask = ready(SECOND);
    ask.body["id"] = SECOND.into();
    let until = asker.clock().now() + chrono::Duration::seconds(60);
    let answer = reply(asker.request(ask, until).await);
    assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
    site.worker.slots.asked().await;
    assert!(script.tree.lock().unwrap().events.is_empty());
    let mut rows = h.doc_watch(&key(SECOND)).await.unwrap();
    let waits = loop {
        let row = rows.next().await.unwrap().unwrap().value;
        assert_eq!(row["status"], "queued", "{row}");
        if let Some(reason) = row["reason"].as_str() {
            break reason.to_owned();
        }
    };
    assert_eq!(
        waits,
        "waits until host-a has looked at its checkouts (queue order: ready) (first by age at 20261218T010000Z)"
    );

    list.send(()).unwrap();
    makes.await.unwrap();
    let freed = script.tree.lock().unwrap().events.clone();
    assert_eq!(freed.len(), 1, "{freed:?}");
    assert_eq!(freed[0]["user"]["build"], FIRST);
    let former = get(h, FIRST).await.unwrap().value;
    assert_eq!(former["status"], "not-run", "{former}");
    make.send(()).unwrap();
    service.stop().await.unwrap();
    ownership.abort();
}

/// Nothing shows yet that a build may start: a checkout can still be a former build's.
#[tokio::test(start_paused = true)]
async fn builds_wait_until_a_first_list_succeeds() {
    let mut site = Looks::new().await;
    let script = site.worker.lane.cfg.script.clone().unwrap();
    script.tree.lock().unwrap().list = None;
    let mut queued = record(FIRST, "queued");
    queued["head"] = "a".repeat(40).into();
    queued["issue"] = 12.into();
    site.h.doc_create(&key(FIRST), queued).await.unwrap();
    let (makes, make) = hold(&script.make);
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    let retry = chrono::Duration::seconds(30);
    while site.waits.recv().await.unwrap() != retry {}

    // The first list has failed. The next one is held.
    script.tree.lock().unwrap().list = Some(json!([]));
    let (lists, list) = hold(&script.list);
    site.clock.advance(retry);
    lists.await.unwrap();
    assert!(site.worker.slots.awaits_look());
    let row = get(site.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["status"], "queued", "{row}");
    list.send(()).unwrap();
    makes.await.unwrap();
    make.send(()).unwrap();
    ownership.abort();
}

/// The last artifact of a task that is over has no builder, and a crash came before its record.
#[tokio::test(start_paused = true)]
async fn a_start_that_recovers_a_claim_waits_for_no_removal() {
    let (memory, _) = fleet();
    let site = Site::scripted(&memory, LINUX).await;
    let script = site.worker.lane.cfg.script.clone().unwrap();
    let h = site.h.as_ref();
    let asked = json!({"event":{"body":{"id":FIRST,"purpose":"artifact","repo":"demo",
        "unit":"demo","head":"a".repeat(40),"platform":"linux","arch":"x86_64"}}});
    let mut row = site.worker.initial(h, FIRST, asked.clone());
    row["landing"] = 12.into();
    unsupported(h, &mut row);
    let claim = json!({"host":LINUX,"unsupported":true,"asked":asked,"landing":12,
        "submission":row});
    let name = format!("{}{FIRST}", landing::CLAIMS);
    h.doc_create(&name, claim).await.unwrap();
    let place = format!("doc.builder.retire.{LINUX}.demo.12");
    had_place(h, LINUX, "demo", 12).await;
    let mut over = ended_with(h, 5, json!([FIRST])).await;
    over["repo"] = "demo".into();
    over["issue"] = 12.into();
    h.doc_create(&place, over).await.unwrap();

    let (lists, list) = hold(&script.list);
    let (removes, remove) = hold(&script.remove);
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    let row = get(h, FIRST).await.unwrap().value;
    assert_eq!(row["not_run_cause"], "no-builder", "{row}");
    lists.await.unwrap();
    assert!(script.tree.lock().unwrap().removed.is_empty());
    list.send(()).unwrap();
    removes.await.unwrap();
    remove.send(()).unwrap();
    let mut rows = h.doc_watch(&place).await.unwrap();
    while rows.next().await.unwrap().unwrap().value["done"] != true {}
    ownership.abort();
}

/// The end of a task is saved during the first list, and so is a build of its next life. The
/// place still stands as it was, so tree would give it to that build, and then remove it.
#[tokio::test(start_paused = true)]
async fn an_end_during_the_first_list_is_carried_out_before_a_build_of_the_next_life() {
    first_list(false, true).await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_read_at_start_holds_only_the_ended_checkout_until_removal() {
    for named in [true, false] {
        first_list(true, named).await;
    }
}

async fn first_list(fail: bool, named: bool) {
    use faulty::{Fault, Faulty};
    use std::sync::atomic::{AtomicBool, Ordering};

    let (memory, clock) = fleet();
    let site = Site::scripted(&memory, LINUX).await;
    let script = site.worker.lane.cfg.script.clone().unwrap();
    let h = site.h.as_ref();
    had_place(h, LINUX, "demo", 12).await;
    script.tree.lock().unwrap().place = Some(crate::lane::scripted::Place {
        opening: Some("first".into()),
        ..Default::default()
    });
    clock.advance(chrono::Duration::seconds(2));
    let (lists, list) = hold(&script.list);
    let name = landing::landing(h, "demo", 12);
    let armed = Arc::new(AtomicBool::new(false));
    let once = armed.clone();
    let saved = name.clone();
    let hub = Faulty::picked(&site.h, move |call, key, _| {
        if call == "get" && key == saved && once.swap(false, Ordering::SeqCst) {
            Fault::Away
        } else {
            Fault::No
        }
    });
    let ownership = site.worker.start(hub).await.unwrap();
    lists.await.unwrap();

    let end = decided((&memory, h), "landed", ("demo", 12), 5).await;
    site.worker.handle(site.h.clone(), &end).await.unwrap();
    let evt = h.stream_state(landing::EVT).await.unwrap();
    let part = json!({"builds":[],"landed_seq":5,"landed_evt":evt.created});
    let landed = site.worker.record_landing(h, "demo", 12, part);
    landed.await.unwrap();
    pass_place(&memory);
    let mut asked = json!({"request":{"body":{"id":SECOND,"repo":"demo","issue":12,"unit":"demo",
        "head":"a".repeat(40),"purpose":"ready","platform":"linux","arch":"x86_64"}}});
    if named {
        asked["request"]["body"]["life"] = 6.into();
    }
    let mut row = site.worker.initial(h, SECOND, asked);
    row["ready_placement"] = "room for both queues".into();
    site.worker.stamp(h, &mut row).await.unwrap();
    assert_eq!(row["admitted"]["seen"], 6);
    assert!(!site.worker.task_over(h, &row).await.unwrap());
    site.worker.submit(site.h.clone(), row).await.unwrap();
    site.worker.slots.asked().await;
    assert!(script.tree.lock().unwrap().removed.is_empty());

    let (removes, remove) = hold(&script.remove);
    let (makes, make) = hold(&script.make);
    armed.store(fail, Ordering::SeqCst);
    let retry = fail.then(|| memory.gate(&format!("get:{name}")));
    list.send(()).unwrap();
    if let Some(retry) = retry {
        site.worker.slots.first_look().await;
        assert!(!armed.load(Ordering::SeqCst));
        // A wake retries the failed read without waiting for the clock.
        owner::replace(h, landing::WAKE, json!({"repo":"demo","issue":12}))
            .await
            .unwrap();
        retry.reached().await;
        let mut other = record(THIRD, "queued");
        other["issue"] = 13.into();
        let cancel = Cancel::default();
        let slot = site.worker.slots.for_build(&other, &cancel);
        let granted = slot.now_or_never().expect("unrelated task can start");
        let _other = granted.unwrap();
        assert!(script.make.lock().unwrap().is_some());
        assert!(script.tree.lock().unwrap().makes.is_empty());
        let row = get(h, SECOND).await.unwrap().value;
        assert_eq!(row["status"], "queued", "{row}");
        retry.open();
    }
    removes.await.unwrap();
    assert_eq!(site.worker.slots.awaits_look(), !fail);
    let row = get(h, SECOND).await.unwrap().value;
    assert_eq!(row["status"], "queued", "{row}");
    remove.send(()).unwrap();
    makes.await.unwrap();
    let removed = script.tree.lock().unwrap().removed.clone();
    assert_eq!(removed, [format!("{LINUX}=demo=12")]);
    let row = get(h, SECOND).await.unwrap().value;
    assert!(pending(&row) && row["gone"].is_null(), "{row}");
    if fail {
        {
            let mut tree = script.tree.lock().unwrap();
            tree.place.as_mut().unwrap().opening = Some("second".into());
        }
        site.worker.resume_landings(h).await.unwrap();
        let tree = script.tree.lock().unwrap();
        assert_eq!(tree.removed.len(), 1);
        let place = tree.place.as_ref().unwrap();
        assert_eq!(place.opening.as_deref(), Some("second"));
    }
    make.send(()).unwrap();
    ownership.abort();
}

/// The list for the checkouts came, and the one that would clear the former command did not.
#[tokio::test(start_paused = true)]
async fn a_host_refuses_once_its_builds_start_and_no_list_has_cleared_a_former_command() {
    let (memory, _) = fleet();
    let site = Site::scripted(&memory, LINUX).await;
    let script = site.worker.lane.cfg.script.clone().unwrap();
    script
        .kept
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let (lists, list) = hold(&script.list);
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    lists.await.unwrap();
    let later = script.clone();
    *script.list.lock().unwrap() = Some(Box::new(move || {
        later.tree.lock().unwrap().list = None;
    }));
    assert!(!site.worker.lane.refuses());
    list.send(()).unwrap();
    site.worker.slots.first_look().await;
    assert!(script.tree.lock().unwrap().list.is_none());
    assert!(site.worker.lane.refuses());
    ownership.abort();
}

/// Whether the command that was left keeps this host from a new checkout shows only in the
/// list. Until then a Ready is placed here, and waits.
#[tokio::test(start_paused = true)]
async fn a_ready_is_placed_on_a_host_whose_first_list_runs_beside_a_former_command() {
    use super::ready_placement::{either, enable, offer, pairs, setup};
    let (memory, _) = setup();
    let site = Site::scripted(&memory, LINUX).await;
    offer(&memory, LINUX, json!(["demo"]), 0).await;
    enable(&site);
    let script = site.worker.lane.cfg.script.clone().unwrap();
    for kept in [&script.kept, &script.kept_outside] {
        kept.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let (lists, list) = hold(&script.list);
    let resources = site.worker.follow_resources(site.h.clone()).await;
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    lists.await.unwrap();
    let h = site.h.as_ref();
    let mut signs = h
        .doc_watch(&format!("doc.builder.sign.{LINUX}"))
        .await
        .unwrap();
    site.worker.admit();
    site.worker.share_placements(h, None).await.unwrap();
    let mut sign = async |so: &dyn Fn(&Value) -> bool| {
        while !so(&signs.next().await.unwrap().unwrap().value) {}
    };
    sign(&|s| s["owner"] != 0 && s["buildable_repositories"] == json!(["demo"])).await;
    let ask = either();
    assert_eq!(pairs(&site, &ask, ready::For::Ask).await, [LINUX]);
    let reply = site.worker.request(site.h.clone(), &ask).await.unwrap();
    assert_eq!(reply.state, hgl_ai_kit::State::Accepted, "{reply:?}");

    // The list shows that it does.
    list.send(()).unwrap();
    sign(&|s| s["refuses"] == true).await;
    assert!(pairs(&site, &ask, ready::For::Ask).await.is_empty());
    ownership.abort();
    resources.abort();
}
