//! hgl-ai#7372: the older build of an author is on another host than its newer one.
use super::{
    absent::{later, look, patience, rescuer},
    away::stop,
    faulty::{Fault, Faulty},
    placement::role_request,
    *,
};

pub(super) const NEW: &str = "20261218-164000-1b0c33";

pub(super) fn of_author(id: &str, head: &str) -> Message {
    let mut ask = role_request(id);
    ask.env.role = Some("implementor".into());
    ask.env.about.as_mut().unwrap().head = Some(head.into());
    ask.body["head"] = head.into();
    ask.body["purpose"] = "iterate".into();
    ask.body["steps"] = json!(["lint"]);
    ask.place = hgl_ai_kit::Place::new("REQ", if id == NEW { 2 } else { 1 });
    ask
}

async fn row(site: &Site, m: &Message) -> Value {
    let (h, id) = (site.h.as_ref(), m.body["id"].as_str().unwrap());
    let asked = json!({"request":m.to_json()});
    let mut r = site.worker.initial(h, id, asked);
    site.worker.stamp(h, &mut r).await.unwrap();
    site.worker.note_order(h, m, &mut r).await.unwrap();
    r
}

#[tokio::test(start_paused = true)]
async fn the_host_of_the_older_build_is_woken_and_stops_it() {
    let (memory, _) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let mut old = row(&a, &of_author(FIRST, &"a".repeat(40))).await;
    old["status"] = "running".into();
    a.h.doc_create(&key(FIRST), old).await.unwrap();
    let cancel = Cancel::default();
    let running = (FIRST.to_owned(), cancel.clone());
    a.worker.active.lock().unwrap().extend([running]);

    b.control("draining").await;
    let new = row(&b, &of_author(NEW, &"b".repeat(40))).await;
    b.worker.submit(b.h.clone(), new).await.unwrap();
    // Only its own builder stops a build.
    assert!(!cancel.is_cancelled());
    assert_eq!(
        get(b.h.as_ref(), FIRST).await.unwrap().value["status"],
        "running"
    );
    let wake = a.h.doc_get(&owner::late_doc(LINUX)).await.unwrap();
    assert!(wake.is_some());
    a.worker.stop_superseded(a.h.as_ref()).await.unwrap();
    assert!(cancel.is_cancelled());

    let d = get(a.h.as_ref(), FIRST).await.unwrap();
    a.worker
        .finish(a.h.as_ref(), d, Some("ended"))
        .await
        .unwrap();
    let row = get(a.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["reason"], superseded::reason(NEW), "{row}");
    a.worker.active.lock().unwrap().clear();
    stop(&b.worker).await;
}

/// A build whose record names its replacement can end while the other builds cannot be read.
#[tokio::test(start_paused = true)]
async fn a_recorded_replacement_is_known_without_the_history() {
    let (memory, _) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let mut old = row(&a, &of_author(FIRST, &"a".repeat(40))).await;
    let unread = Faulty::unheld(&a.h, |_, _, _| Fault::No);
    let by = async |r: &Value| a.worker.superseded(unread.as_ref(), r).await;
    assert!(by(&old).await.is_err());
    old["superseded_by"] = NEW.into();
    assert_eq!(by(&old).await.unwrap().as_deref(), Some(NEW));
}

/// Its ask names the host, so no other builder could run it.
#[tokio::test(start_paused = true)]
async fn a_peer_ends_the_older_build_of_an_absent_host_that_it_cannot_run() {
    for (status, newer) in [("queued", true), ("running", true), ("queued", false)] {
        let (memory, clock) = fleet();
        let a = Site::new(&memory, LINUX).await;
        let b = Site::new(&memory, MAC).await;
        let (peer, _busy) = rescuer(&b).await;
        let mut ask = of_author(FIRST, &"a".repeat(40));
        ask.body["host"] = LINUX.into();
        let mut old = row(&a, &ask).await;
        old["status"] = status.into();
        a.h.doc_create(&key(FIRST), old).await.unwrap();
        if newer {
            let mut new = row(&b, &of_author(NEW, &"b".repeat(40))).await;
            new["status"] = "pass".into();
            new["published"] = true.into();
            b.h.doc_create(&key(NEW), new).await.unwrap();
        }
        let second = chrono::Duration::seconds(1);
        later(&clock, &b, patience() - second).await;
        look(&peer, &b.h).await;
        let saved = get(b.h.as_ref(), FIRST).await.unwrap().value;
        assert_eq!(saved["status"], status, "it may come back: {saved}");
        later(&clock, &b, second).await;
        look(&peer, &b.h).await;
        let saved = get(b.h.as_ref(), FIRST).await.unwrap().value;
        if newer {
            assert_eq!(saved["status"], "not-run", "{saved}");
            assert_eq!(saved["reason"], superseded::reason(NEW), "{saved}");
            assert_eq!(saved["superseded_by"], NEW, "{saved}");
            assert_eq!(saved["published"], true, "{saved}");
        } else {
            assert_eq!(saved["status"], status, "{saved}");
            assert_eq!(saved["host"], LINUX, "{saved}");
        }
        stop(&peer).await;
    }
}
