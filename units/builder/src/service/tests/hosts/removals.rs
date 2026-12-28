//! hgl-ai#6569: no request waits for tree, and one removal runs at a time.
use super::*;
use crate::lane::scripted::Script;
use std::sync::mpsc;
use tokio::sync::oneshot;

const ROW: &str = "doc.builder.retire.host-a.demo.12";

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
            writes.any(|w| w.name == "doc.builder.removal.over" && !w.value["done"].is_null())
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
