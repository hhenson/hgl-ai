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
