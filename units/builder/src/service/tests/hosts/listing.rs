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
    assert_eq!(waits, "waits until host-a has looked at its checkouts");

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
