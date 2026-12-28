//! hgl-ai#6569: no request waits for tree, and one removal runs at a time.
use super::super::faulty::{Fault, Faulty};
use super::*;
use crate::lane::scripted::Script;
use std::sync::mpsc;
use tokio::sync::oneshot;

const ROW: &str = "doc.builder.retire.host-a.demo.12";
const WAY: &str = "doc.builder.way.host-a.over";

pub(super) type Hook = Mutex<Option<Box<dyn FnOnce() + Send>>>;

/// The next command of tree with `hook` says that it runs, and then waits.
pub(super) fn hold(hook: &Hook) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
    let (begun, begins) = oneshot::channel();
    let (go, going) = mpsc::channel();
    *hook.lock().unwrap() = Some(Box::new(move || {
        let _ = begun.send(());
        let _ = going.recv();
    }));
    (begins, go)
}

async fn site() -> (MemoryHub, ScriptedClock, Site, Arc<Script>) {
    let (memory, clock) = fleet();
    let site = Site::scripted(&memory, LINUX).await;
    let script = site.worker.lane.cfg.script.clone().unwrap();
    (memory, clock, site, script)
}

fn removed(script: &Script) -> Vec<String> {
    script.tree.lock().unwrap().removed.clone()
}

async fn journal(h: &dyn Hub) -> Value {
    h.doc_get(ROW)
        .await
        .unwrap()
        .map_or(Value::Null, |d| d.value)
}

fn event(kind: &str, id: &str, about: Value, body: Value) -> Value {
    json!({"env":{"id":id,"kind":kind,"v":if kind == "evt.coordinator.decision" {2} else {1},
        "time":"20261218T172001Z","sender":"test","about":about},"body":body})
}

fn decision(issue: u64, action: &str, trigger: u64) -> Value {
    let id = format!("end-{trigger}-{issue}");
    let about = json!({"repo":"demo","issue":issue});
    let body = json!({"action":action,"state":"applied","trigger":trigger,"rule":"task-end",
        "to":null,"reason":"task ended","candidates":[]});
    event("evt.coordinator.decision", &id, about, body)
}

fn inject(memory: &MemoryHub, event: &Value) -> Message {
    let kind = event["env"]["kind"].as_str().unwrap();
    let bytes = event.to_string().into_bytes();
    let place = memory.inject(kind, bytes.clone());
    let place = place.with_accepted_at(memory.connect("state").clock().now());
    Message::decode(&bytes, place).unwrap()
}

#[tokio::test(start_paused = true)]
async fn requests_are_answered_beside_a_cleanup_a_list_and_their_own_checkout() {
    let (memory, clock, site, script) = site().await;
    let h = site.h.as_ref();
    log_fixture(&site.worker.lane.cfg.root, h, b"abcdef").await;
    let ownership = site.worker.start(site.h.clone()).await.unwrap();
    let mut service = site.serve().await;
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

    // A removal of tree's is held, and an override comes before the build. Tree can hold it
    // up by the clone of the repository, so the place that it names is no matter.
    let (removes, removal) = hold(&script.remove);
    inject(&memory, &decision(13, "closed", 0));
    removes.await.unwrap();
    memory.only("req.builder.override", &["operator"]);
    let operator = memory.connect("operator");
    let until = operator.clock().now() + chrono::Duration::minutes(5);
    let body = json!({"way":"tree-remove","item":{"id":"host-a=demo=14","host":LINUX},
        "reason":"a test"});
    let over = operator.request(
        Draft::new("req.builder.override", body).v(3).id("over"),
        until,
    );
    let beside = async {
        service
            .wait(|s| s.deferred.contains(&"over".to_owned()))
            .await;
        piece("beside-a-removal").await;

        // The checkout of the build itself is held too.
        let (makes, make) = hold(&script.make);
        accepted(SECOND).await;
        makes.await.unwrap();
        let row = get(h, SECOND).await.unwrap().value;
        assert!(row["published"].is_null(), "{row}");
        make.send(()).unwrap();
        assert!(removed(&script).is_empty());

        removal.send(()).unwrap();
        let told = |m: &MemoryHub| {
            let mut writes = m.writes().into_iter();
            writes.any(|w| w.name == WAY && !w.value["done"].is_null())
        };
        memory.until(told).await;
        clock.advance(chrono::Duration::minutes(2));
    };
    let (answer, ()) = tokio::join!(over, beside);
    let answer = reply(answer);
    assert_eq!(answer.body["state"], "done", "{}", answer.body);
    assert_eq!(
        removed(&script),
        ["host-a=demo=13", "host-a=demo=14 --salvage"]
    );

    let (lists, list) = hold(&script.list);
    let (worker, hub) = (site.worker.clone(), site.h.clone());
    let left = tokio::spawn(async move { worker.free_left(hub.as_ref()).await });
    lists.await.unwrap();
    piece("beside-a-list").await;
    accepted(THIRD).await;
    list.send(()).unwrap();
    left.await.unwrap().unwrap();
    service.stop().await.unwrap();
    ownership.abort();
}

/// An event during a removal counts after it, as when each waited for the one before.
#[tokio::test(start_paused = true)]
async fn what_an_event_tells_during_a_removal_counts_after_it() {
    for fails in [false, true] {
        let (memory, _, site, script) = site().await;
        let h = site.h.as_ref();
        let (begun, begins) = oneshot::channel();
        let (go, going) = mpsc::channel::<()>();
        *script.remove.lock().unwrap() = Some(Box::new(move || {
            let _ = begun.send(());
            let _ = going.recv();
            assert!(!fails, "tree fails");
        }));
        let part = |v: Value| site.worker.record_landing(h, "demo", 12, v);
        let removal = part(json!({"ended":true,"ended_seq":50,"builds":[]}));
        let told = async {
            begins.await.unwrap();
            // As `start` has it: the event does not wait for the removal.
            *site.worker.own.lock().unwrap() = Some(site.h.clone());
            part(json!({"builds":[FIRST]})).await.unwrap();
            part(json!({"ended":true,"ended_seq":70})).await.unwrap();
            let row = journal(h).await;
            assert_eq!((&row["builds"], &row["done"]), (&json!([]), &Value::Null));
            go.send(()).unwrap();
        };
        let (removal, ()) = tokio::join!(removal, told);
        removal.unwrap();
        // One that was cut short leaves the same row as one that failed.
        site.worker.resume_landings(h).await.unwrap();
        let row = journal(h).await;
        assert_eq!(row["ended_seq"], 70, "{row}");
        if fails {
            // The artifact that the landing names is waited for now.
            assert!(removed(&script).is_empty());
            assert!(row["done"].is_null());
            let artifact = json!({"id":FIRST,"purpose":"artifact","landing":12,"status":"pass",
                "repo":"demo","unit":"demo","host":MAC,"asked":{}});
            h.doc_create(&key(FIRST), artifact).await.unwrap();
            let claim = json!({"host":MAC,"landing":12,"asked":{}});
            h.doc_create(&landing::claim_doc(FIRST), claim)
                .await
                .unwrap();
            site.worker.resume_landings(h).await.unwrap();
        }
        let row = journal(h).await;
        let expected = match fails {
            true => json!([FIRST]),
            false => json!([]),
        };
        assert_eq!((&row["builds"], &row["done"]), (&expected, &json!(true)));
        assert!(row["removing"].is_null() && row["late"].is_null(), "{row}");
        assert_eq!(removed(&script), ["host-a=demo=12"]);
        drop(memory);
    }
}

/// The place of a finished task, and a build of the task that was opened again.
struct Reopened {
    memory: MemoryHub,
    clock: ScriptedClock,
    site: Site,
    script: Arc<Script>,
}

impl Reopened {
    async fn new() -> Self {
        let (memory, clock, site, script) = site().await;
        Self {
            memory,
            clock,
            site,
            script,
        }
    }

    /// What was removed by the time that a build asks for its checkout.
    fn at_make(&self) -> oneshot::Receiver<Vec<String>> {
        let (tell, told) = oneshot::channel();
        // Weak, as the script keeps the hook.
        let script = Arc::downgrade(&self.script);
        *self.script.make.lock().unwrap() = Some(Box::new(move || {
            let _ = tell.send(removed(&script.upgrade().unwrap()));
        }));
        told
    }

    /// The build waits, once whatever can go on without the clock has done so. Its mark goes
    /// before it asks for anything else.
    async fn still_behind(&self) {
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
        let row = get(self.site.h.as_ref(), SECOND).await.unwrap().value;
        assert!(row["behind_removal"].is_object(), "{row}");
    }

    async fn ask(&self, id: &str) {
        let asker = self.memory.connect("bridge.host-a");
        let mut ask = ready(id).id(id);
        ask.body["id"] = id.into();
        let until = asker.clock().now() + chrono::Duration::seconds(60);
        let answer = reply(asker.request(ask, until).await);
        assert_eq!(answer.body["state"], "accepted", "{}", answer.body);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Asks {
    End,
    /// The hub takes the row of the end, and its answer is lost.
    LostEnd,
    /// The hub does not get that row, and the landings are looked at before the event comes
    /// again.
    AwayEnd,
    /// The same, where the row is there from before the end.
    AwayKnownRow,
    /// Tree removes the place, and the hub rejects the row that says so.
    UnsavedEnd,
    Override,
    /// The hub takes the ask of the override, and its answer is lost.
    LostOverride,
    /// So it is, and the hub does not say then what it holds.
    UnknownOverride,
    /// Tree removes the place, and the hub twice rejects the outcome.
    UnsavedOverride,
}

impl Asks {
    const ALL: [Asks; 9] = [
        Asks::End,
        Asks::LostEnd,
        Asks::AwayEnd,
        Asks::AwayKnownRow,
        Asks::UnsavedEnd,
        Asks::Override,
        Asks::LostOverride,
        Asks::UnknownOverride,
        Asks::UnsavedOverride,
    ];

    /// The calls that fail, one after the other: the call, its document and its fault.
    fn faults(self) -> Vec<(&'static str, &'static str, Fault)> {
        match self {
            Asks::End | Asks::Override => vec![],
            Asks::LostEnd => vec![("create", ROW, Fault::Lost)],
            Asks::AwayEnd => vec![("create", ROW, Fault::Away)],
            Asks::AwayKnownRow => vec![("put", ROW, Fault::Away)],
            Asks::UnsavedEnd => vec![("put", ROW, Fault::Invalid)],
            Asks::LostOverride => vec![("create", WAY, Fault::Lost)],
            Asks::UnknownOverride => {
                vec![("create", WAY, Fault::Lost), ("get", WAY, Fault::Invalid)]
            }
            Asks::UnsavedOverride => vec![("put", WAY, Fault::Invalid); 2],
        }
    }

    /// `h` with those faults, and a signal after the last one.
    fn hub(self, h: &Bus) -> (Bus, Arc<tokio::sync::Notify>) {
        let failed = Arc::new(tokio::sync::Notify::new());
        let (tell, mut faults) = (failed.clone(), self.faults());
        faults.reverse();
        let faults = Mutex::new(faults);
        let faulty = Faulty::picked(h, move |call, name, value| {
            let mut faults = faults.lock().unwrap();
            // The row is written before tree is asked, too.
            let early =
                matches!(faults.last(), Some((.., Fault::Invalid))) && value["done"] != true;
            if faults.last().is_none_or(|f| (f.0, f.1) != (call, name))
                || (call, name) == ("put", ROW) && early
            {
                return Fault::No;
            }
            let (.., fault) = faults.pop().unwrap();
            if faults.is_empty() {
                tell.notify_one();
            }
            fault
        });
        (faulty, failed)
    }
}

/// A build comes behind the removals of its place that were asked for before it.
#[tokio::test(start_paused = true)]
async fn a_build_of_a_reopened_task_waits_for_the_removal_before_it_and_outlives_it() {
    for asks in Asks::ALL {
        let by_override = !matches!(
            asks,
            Asks::End | Asks::LostEnd | Asks::AwayEnd | Asks::AwayKnownRow | Asks::UnsavedEnd
        );
        let mut at = Reopened::new().await;
        let (hub, failed) = asks.hub(&at.site.h);
        at.site.h = hub;
        let (memory, script, h) = (&at.memory, &at.script, at.site.h.as_ref());
        let ownership = at.site.worker.start(at.site.h.clone()).await.unwrap();
        let mut service = at.site.serve().await;
        // The removal of another task keeps tree.
        let (removes, removal) = hold(&script.remove);
        let mut removal = Some(removal);
        inject(memory, &decision(13, "closed", 0));
        removes.await.unwrap();
        let mut made = at.at_make();

        memory.only("req.builder.override", &["operator"]);
        let operator = memory.connect("operator");
        let over = async {
            if by_override {
                let body = json!({"way":"tree-remove","reason":"a test",
                    "item":{"id":"host-a=demo=12","host":LINUX}});
                let until = operator.clock().now() + chrono::Duration::minutes(5);
                let over = Draft::new("req.builder.override", body).v(3).id("over");
                let answer = reply(operator.request(over, until).await);
                assert_eq!(answer.body["state"], "done", "{}", answer.body);
            }
        };
        let beside = async {
            let over = "over".to_owned();
            match asks {
                Asks::End | Asks::UnsavedEnd => {
                    inject(memory, &decision(12, "closed", 0));
                    service.wait(|s| s.handled.len() == 2).await;
                    at.ask(SECOND).await;
                }
                Asks::LostEnd => {
                    inject(memory, &decision(12, "closed", 0));
                    service.wait(|s| s.stuck.is_some()).await;
                    at.ask(SECOND).await;
                    at.clock.advance(chrono::Duration::seconds(30));
                    service.wait(|s| s.handled.len() == 2).await;
                }
                Asks::AwayEnd | Asks::AwayKnownRow => {
                    if asks == Asks::AwayKnownRow {
                        let row = json!({"repo":"demo","issue":12,"builds":[]});
                        h.doc_create(ROW, row).await.unwrap();
                    }
                    inject(memory, &decision(12, "closed", 0));
                    service.wait(|s| s.stuck.is_some()).await;
                    at.ask(SECOND).await;
                    removal.take().unwrap().send(()).unwrap();
                    at.site.worker.resume_landings(h).await.unwrap();
                    at.still_behind().await;
                    at.clock.advance(chrono::Duration::seconds(30));
                    service.wait(|s| s.handled.len() == 2).await;
                }
                Asks::Override | Asks::UnsavedOverride => {
                    service.wait(|s| s.deferred.contains(&over)).await;
                    at.ask(SECOND).await;
                }
                Asks::UnknownOverride => {
                    memory
                        .until(|m| m.writes().iter().any(|w| w.name == WAY))
                        .await;
                    at.clock.advance(chrono::Duration::seconds(15));
                    service.wait(|s| s.deferred.contains(&over)).await;
                    at.ask(SECOND).await;
                    at.clock.advance(chrono::Duration::seconds(30));
                    service.wait(|s| s.deferred.len() == 2).await;
                }
                Asks::LostOverride => {
                    let asked = |m: &MemoryHub| m.writes().iter().any(|w| w.name == WAY);
                    memory.until(asked).await;
                    let retry = async {
                        // The build is not taken before the hub has said what it holds.
                        memory
                            .until(|m| {
                                m.stored()
                                    .iter()
                                    .any(|s| s.subject.ends_with("builder.run"))
                            })
                            .await;
                        assert!(h.doc_get(&key(SECOND)).await.unwrap().is_none());
                        at.clock.advance(chrono::Duration::seconds(15));
                    };
                    tokio::join!(at.ask(SECOND), retry);
                    service.wait(|s| s.deferred.contains(&over)).await;
                }
            }
            let own = match by_override {
                true => "host-a=demo=12 --salvage",
                false => "host-a=demo=12",
            };
            if matches!(asks, Asks::AwayEnd | Asks::AwayKnownRow) {
                assert_eq!(made.await.unwrap(), ["host-a=demo=13", own]);
                return;
            }
            let row = get(h, SECOND).await.unwrap().value;
            assert_eq!(row["status"], "queued");
            let by = &row["behind_removal"]["by"][0];
            assert!(by.as_str().unwrap().starts_with(match by_override {
                true => "over",
                false => ROW,
            }));
            assert!(made.try_recv().is_err());
            removal.take().unwrap().send(()).unwrap();
            let mut expected = vec!["host-a=demo=13", own];
            if matches!(asks, Asks::UnsavedEnd | Asks::UnsavedOverride) {
                failed.notified().await;
                at.still_behind().await;
                at.clock.advance(chrono::Duration::seconds(30));
                if asks == Asks::UnsavedEnd {
                    expected.push(own);
                }
            }
            assert_eq!(made.await.unwrap(), expected);
            let row = get(h, SECOND).await.unwrap().value;
            assert!(row["behind_removal"].is_null(), "{row}");
            assert_ne!(row["not_run_cause"], "ended", "{row}");
            at.clock.advance(chrono::Duration::minutes(2));
        };
        tokio::join!(over, beside);
        service.stop().await.unwrap();
        ownership.abort();
    }
}

/// The hub surely does not hold the ask, so nothing is removed and no build waits.
#[tokio::test(start_paused = true)]
async fn an_override_whose_ask_the_hub_rejects_is_refused_and_holds_up_no_build() {
    let mut at = Reopened::new().await;
    at.site.h = Faulty::at(&at.site.h, "create", WAY, Fault::Invalid, 1);
    let ownership = at.site.worker.start(at.site.h.clone()).await.unwrap();
    let service = at.site.serve().await;
    let made = at.at_make();
    at.memory.only("req.builder.override", &["operator"]);
    let operator = at.memory.connect("operator");
    let body = json!({"way":"tree-remove","reason":"a test",
        "item":{"id":"host-a=demo=12","host":LINUX}});
    let until = operator.clock().now() + chrono::Duration::minutes(5);
    let over = Draft::new("req.builder.override", body).v(3).id("over");
    let answer = reply(operator.request(over, until).await);
    assert_eq!(answer.body["state"], "refused", "{}", answer.body);
    at.ask(SECOND).await;
    assert!(made.await.unwrap().is_empty());
    service.stop().await.unwrap();
    ownership.abort();
}

/// The task ends again while the build still waits for the removal by the former end.
#[tokio::test(start_paused = true)]
async fn a_later_end_of_the_task_ends_the_build_that_waits_for_a_removal() {
    // The removal that tree holds is of another task, or the one that the build waits for.
    for held in [13, 12] {
        let at = Reopened::new().await;
        let (memory, h) = (&at.memory, at.site.h.as_ref());
        let ownership = at.site.worker.start(at.site.h.clone()).await.unwrap();
        let mut service = at.site.serve().await;
        let (removes, removal) = hold(&at.script.remove);
        let mut made = at.at_make();
        inject(memory, &decision(held, "closed", 0));
        removes.await.unwrap();
        if held != 12 {
            inject(memory, &decision(12, "closed", 0));
        }
        let ends = if held == 12 { 1 } else { 2 };
        service.wait(|s| s.handled.len() == ends).await;
        at.ask(SECOND).await;
        assert!(get(h, SECOND).await.unwrap().value["behind_removal"].is_object());

        inject(memory, &decision(12, "closed", 1));
        service.wait(|s| s.handled.len() == ends + 1).await;
        let mut build = h.doc_watch(&key(SECOND)).await.unwrap();
        removal.send(()).unwrap();
        let row = loop {
            let row = build.next().await.unwrap().unwrap().value;
            if !pending(&row) {
                break row;
            }
        };
        assert_eq!(row["status"], "not-run", "{row}");
        assert_eq!(row["not_run_cause"], "ended", "{row}");
        assert!(made.try_recv().is_err());
        service.stop().await.unwrap();
        ownership.abort();
    }
}

/// The builder stopped before it came to the removals.
#[tokio::test(start_paused = true)]
async fn a_restart_keeps_a_build_behind_the_removal_before_it() {
    // The row of the end is there, or the event still has to write it.
    for (by_override, there) in [(false, true), (false, false), (true, true)] {
        let at = Reopened::new().await;
        let h = at.site.h.as_ref();
        let ask = json!({"env":{"id":"original","sender":"bridge.host-a","kind":"req.builder.run",
            "about":{"repo":"demo","issue":12}},
            "body":{"id":SECOND,"repo":"demo","issue":12,"unit":"demo","head":"a".repeat(40),
            "purpose":"ready","platform":"linux","arch":"x86_64"}});
        let worker = &at.site.worker;
        let mut build = worker.initial(h, SECOND, json!({"request":ask}));
        let by = match by_override {
            true => "over".to_owned(),
            false => format!("{ROW}@50"),
        };
        build["behind_removal"] = json!({"by":[by],"ended_seq":50});
        h.doc_create(&key(SECOND), build).await.unwrap();
        let (name, row) = match by_override {
            true => (
                WAY,
                json!({"way":"tree-remove","item":{"id":"host-a=demo=12","host":LINUX}}),
            ),
            false => (
                ROW,
                json!({"repo":"demo","issue":12,"ended":true,"ended_seq":50,"builds":[]}),
            ),
        };
        if there {
            h.doc_create(name, row).await.unwrap();
        }
        let made = at.at_make();
        let ownership = at.site.worker.start(at.site.h.clone()).await.unwrap();
        if !there {
            at.still_behind().await;
            let end = json!({"ended":true,"ended_seq":50,"builds":[]});
            let told = worker.record_landing(h, "demo", 12, end);
            told.await.unwrap();
        }
        let made = made.await.unwrap();
        assert_eq!(made.len(), 1, "{made:?}");
        assert!(made[0].starts_with("host-a=demo=12"), "{made:?}");
        at.memory
            .until(|m| {
                let mut writes = m.writes().into_iter();
                writes.any(|w| w.name == name && !w.value["done"].is_null())
            })
            .await;
        ownership.abort();
    }
}

/// It notes the units whose recipe it takes. The hook holds the first one.
#[derive(Default)]
struct Held(Hook, Mutex<Vec<String>>);
impl Admin for Held {
    fn remove_place(&self, _: &str) -> Result<Value> {
        unreachable!()
    }
    fn refresh(&self, _: &str, unit: &str) -> Result<()> {
        let hook = self.0.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        self.1.lock().unwrap().push(unit.into());
        Ok(())
    }
}

/// A recipe activation makes a checkout, for which tree can wait as long as for a removal.
#[tokio::test(start_paused = true)]
async fn requests_are_answered_beside_a_recipe_activation_and_a_second_one_waits() {
    let mut at = Reopened::new().await;
    let admin = Arc::new(Held::default());
    at.site.worker = at.site.worker.clone().with_admin(admin.clone());
    let ownership = at.site.worker.start(at.site.h.clone()).await.unwrap();
    let mut service = at.site.serve().await;
    let (begins, go) = hold(&admin.0);
    at.memory.only("req.builder.override", &["operator"]);
    let operator = at.memory.connect("operator");
    let until = operator.clock().now() + chrono::Duration::minutes(5);
    let activate = async |unit: &str| {
        let body = json!({"way":"recipe","item":{"id":unit,"repo":"demo"},"reason":"a test"});
        let mut ask = Draft::new("req.builder.override", body).v(3).id(unit);
        ask = ask.host(LINUX);
        let answer = reply(operator.request(ask, until).await);
        assert_eq!(answer.body["state"], "done", "{}", answer.body);
    };
    let beside = async {
        begins.await.unwrap();
        service.wait(|s| s.deferred.len() >= 2).await;
        at.ask(SECOND).await;
        assert!(admin.1.lock().unwrap().is_empty());
        go.send(()).unwrap();
        let done = |m: &MemoryHub| {
            let writes = m.writes().into_iter();
            let ways = writes.filter(|w| w.name.starts_with("doc.builder.way."));
            ways.filter(|w| !w.value["done"].is_null()).count() == 2
        };
        at.memory.until(done).await;
        at.clock.advance(chrono::Duration::minutes(2));
    };
    tokio::join!(activate("demo"), activate("other"), beside);
    assert_eq!(*admin.1.lock().unwrap(), ["demo", "other"]);
    service.stop().await.unwrap();
    ownership.abort();
}

/// The keys of the asks are in another order than the asks.
#[tokio::test(start_paused = true)]
async fn a_restart_goes_on_with_the_overrides_in_the_order_in_which_they_came() {
    let mut at = Reopened::new().await;
    let admin = Arc::new(Held::default());
    at.site.worker = at.site.worker.clone().with_admin(admin.clone());
    let h = at.site.h.as_ref();
    for id in ["c", "a", "d", "b"] {
        let ask = json!({"way":"recipe","item":{"id":id,"repo":"demo"},"host":LINUX});
        let name = format!("doc.builder.way.host-a.{id}");
        h.doc_create(&name, ask).await.unwrap();
    }
    let ownership = at.site.worker.start(at.site.h.clone()).await.unwrap();
    let done = |m: &MemoryHub| {
        let writes = m.writes().into_iter();
        writes.filter(|w| !w.value["done"].is_null()).count() == 4
    };
    at.memory.until(done).await;
    assert_eq!(*admin.1.lock().unwrap(), ["c", "a", "d", "b"]);
    ownership.abort();
}
